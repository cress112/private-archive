# /// script
# requires-python = ">=3.10"
# ///
"""Fault/interrupt tests of the real fixture CLI. Uses only loopback HTTP."""
import argparse,contextlib,http.server,json,os,pathlib,signal,socket,sqlite3,subprocess,tempfile,threading,time,urllib.parse
ROOT=pathlib.Path(__file__).resolve().parents[2]
class Server(http.server.ThreadingHTTPServer):daemon_threads=True;block_on_close=False
class State:
    def __init__(self,route):self.route=route;self.seen=[];self.lock=threading.Lock();self.part=threading.Event();self.release=threading.Event()
class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version="HTTP/1.1"
    def log_message(self,*args):pass
    def handle_request(self):
        length=int(self.headers.get("Content-Length","0"));remaining=length
        while remaining:
            block=self.rfile.read(min(65536,remaining))
            if not block:break
            remaining-=len(block)
        request={"method":self.command,"path":self.path,"length":length,"copy":self.headers.get("x-amz-copy-source") is not None}
        request["headers"] = {
            name: self.headers[name]
            for name in ("if-match", "if-none-match", "x-amz-copy-source", "x-amz-copy-source-if-match")
            if name in self.headers
        }
        with self.server.state.lock:self.server.state.seen.append(request)
        status,headers,body,hang=self.server.state.route(request,self.server.state)
        if hang:self.server.state.part.set();self.server.state.release.wait(60)
        if status==0:
            self.close_connection=True;self.connection.shutdown(socket.SHUT_RDWR);return
        try:
            self.send_response(status);self.send_header("Content-Length",str(headers.pop("Content-Length",len(body))));self.send_header("x-amz-request-id","fault-request")
            for name,value in headers.items():self.send_header(name,value)
            self.send_header("Connection","close");self.end_headers()
            if self.command!="HEAD":self.wfile.write(body)
            self.wfile.flush()
        except (BrokenPipeError,ConnectionResetError):pass
        self.close_connection=True
    do_HEAD=do_GET=do_PUT=do_POST=do_DELETE=handle_request
@contextlib.contextmanager
def fixture(route,handler=Handler):
    state=State(route);server=Server(("127.0.0.1",0),handler);server.state=state;thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
    try:yield state,f"http://127.0.0.1:{server.server_port}"
    finally:state.release.set();server.shutdown();server.server_close();thread.join()
def response(status=200,body=b"",headers=None,hang=False):return status,dict(headers or {}),body,hang
def error(status=500):return response(status,b"<Error><Code>InternalError</Code><Message>injected failure</Message></Error>")
def head(size=0,**headers):return response(headers={"Content-Length":size,**headers})
def request_kind(request):
    query=urllib.parse.parse_qs(urllib.parse.urlsplit(request["path"]).query,keep_blank_values=True)
    return "list" if "list-type"in query else "create"if"uploads"in query else"abort"if request["method"]=="DELETE"else"complete"if request["method"]=="POST"else request["method"].lower()
def command(binary,endpoint,work,args):return[str(binary),"--test-endpoint",endpoint,"--config",str(work/"config"),"--index-location",str(work/"index.db"),*args]
def environment(work):
    env={k:v for k,v in os.environ.items()if not k.startswith("AWS_")};env["HOME"]=str(work/"home");return env
def run(binary,endpoint,work,args,expected):
    result=subprocess.run(command(binary,endpoint,work,args),cwd=work,env=environment(work),capture_output=True,timeout=58)
    assert result.returncode==expected,(result.returncode,result.stderr.decode());assert b"warning"not in result.stdout;return result

def retry_cases(binary, work):
    work.mkdir()
    config = work / "config"
    config.write_text("[copy]\nretry-count = 2\n")
    source = work / "files"
    source.mkdir()
    for name in ("a", "b"):
        (source / name).write_bytes(b"x")
    arrivals = {name: [] for name in ("a", "b")}

    def temporary_upload_errors(request, state):
        name = urllib.parse.urlsplit(request["path"]).path.rsplit("/", 1)[-1]
        with state.lock:
            if request["method"] == "HEAD":
                return head(1) if len(arrivals[name]) == 3 else response(404)
            arrivals[name].append(time.monotonic())
            attempt = len(arrivals[name])
        if attempt == 1 and name == "a":
            return response(0)
        return error(503) if attempt <= 2 else response()

    with fixture(temporary_upload_errors) as (_, endpoint):
        result = run(binary, endpoint, work, ["cp", str(source), "s3://bucket/retry/", "--recursive"], 0)
        assert len(result.stdout.splitlines()) == 2
        for times in arrivals.values():
            assert len(times) == 3 and times[1] - times[0] >= .95 and times[2] - times[1] >= 1.95, times

    with fixture(lambda request, state: response(404) if request["method"] == "HEAD" else error(503)) as (state, endpoint):
        run(binary, endpoint, work, ["cp", str(source / "a"), "s3://bucket/retry/a", "--retry-count", "0"], 1)
        assert sum(request["method"] == "PUT" for request in state.seen) == 1
    assert config.read_text() == "[copy]\nretry-count = 2\n"

    with fixture(lambda request, state: response(403)) as (state, endpoint):
        run(binary, endpoint, work, ["cp", str(source / "a"), "s3://bucket/retry/a"], 1)
        assert [request["method"] for request in state.seen] == ["HEAD"]

    def head_then_body_failure(request, state):
        if request["method"] == "HEAD":
            return error(503) if len(state.seen) == 1 else response(404)
        return error(503)

    with fixture(head_then_body_failure) as (state, endpoint):
        run(binary, endpoint, work, ["cp", str(source / "a"), "s3://bucket/retry/a", "--retry-count", "1"], 1)
        assert [request["method"] for request in state.seen] == ["HEAD", "HEAD", "PUT"]

    config.write_text("[copy]\nretry-count = 0\n")
    def interrupted_download(request, state):
        if request["method"] == "HEAD":
            return head(2)
        if sum(request["method"] == "GET" for request in state.seen) == 1:
            return response(body=b"x", headers={"Content-Length": "2"})
        return response(body=b"xy")

    destination = work / "download"
    destination.write_bytes(b"original")
    with fixture(interrupted_download) as (state, endpoint):
        run(binary, endpoint, work, ["cp", "s3://bucket/retry/download", str(destination), "--retry-count", "1"], 0)
        assert destination.read_bytes() == b"xy"
        assert [request["method"] for request in state.seen] == ["HEAD", "GET", "GET"]
    assert config.read_text() == "[copy]\nretry-count = 0\n"

    large = work / "multipart"
    size = 17 * 1024 * 1024
    with large.open("wb") as output:
        output.truncate(size)
    multipart_events = []

    def interrupted_part(request, state):
        kind = request_kind(request)
        if kind == "head":
            return head(size) if "complete" in multipart_events else response(404)
        if kind == "create":
            upload_id = f"attempt-{multipart_events.count('create') + 1}"
            multipart_events.append("create")
            return response(body=f"<InitiateMultipartUploadResult><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>".encode())
        upload_id = urllib.parse.parse_qs(urllib.parse.urlsplit(request["path"]).query)["uploadId"][0]
        if kind == "abort":
            multipart_events.append(f"abort:{upload_id}")
            return response(204)
        if kind == "put":
            return response(0) if upload_id == "attempt-1" else response(headers={"ETag": '"part"'})
        assert upload_id == "attempt-2"
        multipart_events.append("complete")
        return response(body=b'<CompleteMultipartUploadResult><ETag>"file"</ETag></CompleteMultipartUploadResult>')

    with fixture(interrupted_part) as (_, endpoint):
        result = run(binary, endpoint, work, ["cp", str(large), "s3://bucket/retry/multipart", "--retry-count", "1"], 0)
        assert len(result.stdout.splitlines()) == 1
        assert multipart_events == ["create", "abort:attempt-1", "create", "complete"], multipart_events
    return [
        "per-file retry budgets with 1s and 2s backoff; lost upload response and HTTP 503 recover",
        "CLI zero and positive retry overrides are transient; permission failure is not retried",
        "preflight HEAD and body share one file retry budget",
        "interrupted download retries from the beginning and replaces the verified destination",
        "lost upload-part response aborts the old ID before a full file retry",
    ]

def main():
    parser=argparse.ArgumentParser();parser.add_argument("--binary",type=pathlib.Path,default=ROOT/"target/debug/private-archive");parser.add_argument("--report",type=pathlib.Path,required=True);args=parser.parse_args();binary=args.binary.resolve();passed=[]
    with tempfile.TemporaryDirectory(prefix="private-archive-fault-")as directory:
        work=pathlib.Path(directory);(work/"config").write_text("");out=work/"output"
        passed.extend(retry_cases(binary, work / "retries"))
        for status in [403,404,500]:
            with fixture(lambda request,state:response(status))as(state,endpoint):
                result=run(binary,endpoint,work,["cp","s3://bucket/source",str(out)],1);assert len(state.seen)==1 and state.seen[0]["method"]=="HEAD";assert b"fault-request"in result.stderr;assert result.stdout==b"";passed.append(f"HEAD {status}: one request, no transfer")
        def late_list(request,state):
            kind=request_kind(request)
            if kind=="list":
                if "continuation-token"in request["path"]:return error()
                return response(body=b"<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>later</NextContinuationToken><Contents><Key>src/a</Key><Size>1</Size></Contents></ListBucketResult>")
            return head(1)if"/src/"in request["path"]else response(404)
        with fixture(late_list)as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/src","s3://bucket/dest","--recursive"],1);assert not any(request_kind(r)=="put"or(request_kind(r)=="get")for r in state.seen);assert result.stdout==b"";passed.append("late LIST failure: zero body/copy requests")
        for corrupt in [False,True]:
            out.write_bytes(b"original")
            def broken(request,state):
                if request["method"]=="HEAD":return head(3)
                return response(body=b"abc"if corrupt else b"ab",headers={"Content-Length":3,"x-amz-checksum-type":"FULL_OBJECT","x-amz-checksum-crc32":"AAAAAA=="})
            with fixture(broken)as(state,endpoint):
                result=run(binary,endpoint,work,["cp","s3://bucket/source",str(out)],1);assert out.read_bytes()==b"original";assert result.stdout==b"";assert not list(work.glob(".private-archive-*"));passed.append("bad checksum preserves destination"if corrupt else"short GET preserves destination")
        def copy_route(request,state):
            if request["method"] == "HEAD":
                if "/source" in request["path"]:
                    return head(ETag='"source"')
                return head(ETag='"copy"') if any(r["method"] == "PUT" for r in state.seen) else response(404)
            return response(body=b'<CopyObjectResult><ETag>"copy"</ETag></CopyObjectResult>')
        with fixture(lambda request,state: response(200,b"<Error><Code>InternalError</Code><Message>embedded</Message></Error>")if request["method"]=="PUT"else copy_route(request,state))as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/source","s3://bucket/dest"],1);assert sum(r["method"]=="PUT"for r in state.seen)==1;assert result.stdout==b"";passed.append("Copy HTTP 200 Error: failure without retry")
        with fixture(lambda request,state:response(0)if request["method"]=="PUT"else copy_route(request,state))as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/source","s3://bucket/dest"],1)
            assert b"outcome=Unknown"in result.stderr;assert result.stdout==b"";assert sum(r["method"]=="PUT"for r in state.seen)==1
            passed.append("lost mutation response: Unknown, exit1, no success or retry")
        (work/"index.db").write_bytes(b"broken index")
        with fixture(copy_route)as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/source","s3://bucket/dest"],0);assert b"[Index]"in result.stderr;assert (work/"index.db").read_bytes()==b"broken index";assert result.stdout.startswith(b"copy ");passed.append("corrupt index warning with successful copy, corrupt bytes preserved")
        (work/"index.db").unlink()
        def unknown_attributes(request,state):
            headers={"x-amz-meta-private-archive-version":"1","x-amz-meta-private-archive-mtime":"bad","x-amz-meta-private-archive-mode":"9999"}
            if request["method"]=="HEAD":return head(1,**headers)
            return response(body=b"x",headers=headers)
        with fixture(unknown_attributes)as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/source",str(out)],0);assert out.read_bytes()==b"x";assert b"[Attributes]"in result.stderr;passed.append("malformed/missing attributes warn; body succeeds")
        partial=work/"partial";partial.mkdir();(partial/"b").write_bytes(b"existing b")
        def partial_route(request,state):
            kind=request_kind(request)
            if kind=="list":return response(body=b"<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>src/a</Key><Size>1</Size></Contents><Contents><Key>src/b</Key><Size>3</Size></Contents><Contents><Key>src/c</Key><Size>1</Size></Contents></ListBucketResult>")
            if kind=="head":return head(3 if "/src/b"in request["path"]else 1)
            if "/src/b"in request["path"]:
                deadline=time.monotonic()+5
                while not (partial/"a").exists() and time.monotonic()<deadline:time.sleep(.01)
                return response(body=b"ab",headers={"Content-Length":3})
            return response(body=b"a")
        with fixture(partial_route)as(state,endpoint):
            result=run(binary,endpoint,work,["cp","s3://bucket/src",str(partial),"--recursive"],1)
            assert (partial/"a").read_bytes()==b"a";assert (partial/"b").read_bytes()==b"existing b"
            assert len(result.stdout.splitlines())==1+int((partial/"c").exists())
            passed.append("confirmed download output and existing failed destination preserved")
        parallel=work/"parallel";parallel.mkdir()
        for name in range(6):(parallel/str(name)).write_bytes(b"a")
        def denied_destination(request,state):
            if request["method"]=="HEAD":
                return response(403 if request["path"].endswith("/3") else 404)
            return response()
        with fixture(denied_destination)as(state,endpoint):
            result=run(binary,endpoint,work,["cp",str(parallel),"s3://bucket/parallel/","--recursive"],1)
            assert result.stdout==b"" and b"fault-request" in result.stderr
            assert all(request["method"]=="HEAD" for request in state.seen)
            passed.append("one denied destination in parallel preflight prevents all body transfers")
        for lost_response in [False,True]:
            uploads=[]
            def parallel_failure(request,state):
                path=urllib.parse.urlsplit(request["path"]).path
                if request["method"]=="HEAD":
                    with state.lock:return head(1) if len(uploads)>1 and path==uploads[1] else response(404)
                with state.lock:
                    uploads.append(path)
                    first=len(uploads)==1
                if first:
                    assert state.part.wait(5),"second upload did not start"
                    return response(0) if lost_response else error()
                state.part.set()
                time.sleep(.25)
                return response()
            with fixture(parallel_failure)as(state,endpoint):
                result=run(binary,endpoint,work,["cp",str(parallel),"s3://bucket/parallel/","--recursive"],1)
                assert len(uploads)==2,uploads
                assert len(result.stdout.splitlines())==1 and uploads[1].encode() in result.stdout,(result.stdout,result.stderr,uploads)
                assert (b"outcome=Unknown" if lost_response else b"fault-request") in result.stderr
                problem="lost response" if lost_response else "HTTP error"
                passed.append(f"parallel PUT {problem} stops new uploads and reports the active confirmed success")
        source=work/"source"
        with source.open("wb")as file:
            for _ in range(17):file.write(b"x"*(1024*1024))
        def upload_route(request,state):
            kind=request_kind(request)
            if kind=="head":return response(404)
            if kind=="create":return response(body=b"<InitiateMultipartUploadResult><UploadId>own-upload-only</UploadId></InitiateMultipartUploadResult>")
            assert"uploadId=own-upload-only"in request["path"],request
            return error()
        with fixture(upload_route)as(state,endpoint):
            result=run(binary,endpoint,work,["cp",str(source),"s3://bucket/dest"],1);assert sum(request_kind(r)=="abort"for r in state.seen)==1;assert not any(request_kind(r)=="complete"for r in state.seen);assert b"[Cleanup]"in result.stderr;assert result.stdout==b"";passed.append("part failure stops; Abort own ID once; Abort failure warning preserves original failure")
        def stalled(request,state):
            kind=request_kind(request)
            if kind=="head":return response(404)
            if kind=="create":return response(body=b"<InitiateMultipartUploadResult><UploadId>own-stalled-upload</UploadId></InitiateMultipartUploadResult>")
            assert"uploadId=own-stalled-upload"in request["path"]
            if kind=="abort":return response(204,hang=True)
            return response(headers={"ETag":'"part"'},hang=True)
        with fixture(stalled)as(state,endpoint):
            process=subprocess.Popen(command(binary,endpoint,work,["cp",str(source),"s3://bucket/dest"]),cwd=work,env=environment(work),stdout=subprocess.PIPE,stderr=subprocess.PIPE)
            assert state.part.wait(15);start=time.monotonic();process.send_signal(signal.SIGINT);stdout,stderr=process.communicate(timeout=52);elapsed=time.monotonic()-start;assert process.returncode==130,(process.returncode,stderr.decode());assert elapsed<=50;assert not stdout;assert sum(request_kind(r)=="abort"for r in state.seen)==1;assert not any(request_kind(r)=="complete"for r in state.seen);passed.append(f"SIGINT with unresponsive parts and Abort: exit130 in {elapsed:.3f}s, own Abort once")
        small=work/"small";small.write_bytes(b"x")
        def unresponsive_put(request,state):return response(404)if request["method"]=="HEAD"else response(hang=True)
        with fixture(unresponsive_put)as(state,endpoint):
            process=subprocess.Popen(command(binary,endpoint,work,["cp",str(small),"s3://bucket/dest"]),cwd=work,env=environment(work),stdout=subprocess.PIPE,stderr=subprocess.PIPE)
            assert state.part.wait(15);start=time.monotonic();process.send_signal(signal.SIGINT);stdout,stderr=process.communicate(timeout=35);elapsed=time.monotonic()-start
            assert process.returncode==130,(process.returncode,stderr.decode());assert b"outcome=Unknown"in stderr;assert not stdout;assert sum(r["method"]=="PUT"for r in state.seen)==1
            passed.append(f"SIGINT during single PUT with lost response: Unknown + exit130 in {elapsed:.3f}s, no retry")
        small.unlink()
        source.unlink()
        with fixture(copy_route)as(state,endpoint):
            process=subprocess.Popen(command(binary,endpoint,work,["cp","s3://bucket/source","s3://bucket/dest"]),cwd=work,env=environment(work),stdout=subprocess.PIPE,stderr=subprocess.PIPE);process.stdout.close();stderr=process.stderr.read();code=process.wait(timeout=10);assert code==1,(code,stderr);assert sum(r["method"]=="PUT"for r in state.seen)==1;assert sqlite3.connect(work/"index.db").execute("SELECT count(*) FROM objects WHERE object_key=?",(b"dest",)).fetchone()[0]==1;passed.append("broken stdout errors after confirmed copy; destination index record retained")
    args.report.write_text(json.dumps({"passed":passed,"count":len(passed)},indent=2)+"\n");print(json.dumps({"passed":passed,"count":len(passed)}),flush=True)
if __name__=="__main__":main()
