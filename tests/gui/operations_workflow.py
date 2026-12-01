"""Exercise archive operation forms and results in a native Slint window."""

import argparse
import json
import pathlib
import platform
import tempfile
import time
import urllib.parse
import uuid

from workflow import Runner, faults, idle, index_files, listing, seed, select, shot, wait_state


def action(name, **fields):
    return {"action": name, **fields}


def form(kind, **fields):
    return [action("form", kind=kind), action("form_values", **fields), action("form_submit")]


def wait_jobs(**fields):
    return action("wait_jobs", **fields)


def rows(state, column=0):
    return [row["uri"] for row in state["columns"][column]["rows"]]


def by_id(state, number):
    return next(job for job in state["jobs"] if job["id"] == str(number))


def copy_roundtrip(binary, cli, images, work):
    endpoint = "http://127.0.0.1:18333"
    uri = f"s3://private-archive-test/gui-actions-{uuid.uuid4().hex}/"
    directory = work / "source"
    (directory / "sub").mkdir(parents=True)
    (directory / "a.bin").write_bytes(b"old content")
    (directory / "skip.tmp").write_bytes(b"excluded")
    (directory / "sub" / "deep.bin").write_bytes(b"too deep")
    replacement = work / "replacement"
    replacement.write_bytes(b"replacement bytes\0")
    received = work / "received"
    (work / "config").write_text("ignore=['*.tmp']\n")
    runner = Runner(binary, work, images, endpoint)
    try:
        actions = [shot("empty")]
        for index, fields in enumerate([
            {"source": str(directory), "destination": uri + "input/", "recursive": True, "depth": "1"},
            {"source": str(replacement), "destination": uri + "input/a.bin"},
            {"source": uri + "input/a.bin", "destination": uri + "clone.bin"},
            {"source": uri + "clone.bin", "destination": str(received)},
        ], 1):
            actions += form(1, **fields) + [wait_jobs(count=index, active=0)]
        actions += form(1, source=str(replacement), destination=uri + "destination.tmp")
        actions += [wait_jobs(count=5, active=0)]
        actions += [shot("stale"), action("jobs"), action("job_select", id="4"),
                    action("wait_results", count=1), shot("copied"), action("jobs_close")]
        actions += form(0, source=uri, recursive=True) + [action("wait_form"), shot("listing")]
        actions += [select(0, uri + "clone.bin", "object"), shot("detail"),
                    action("form", kind=2), action("use_selection"), shot("selected-form"), action("form_close")]
        states = runner.run("copy-roundtrip", actions)
        assert not rows(states["empty"]) and not rows(states["stale"])
        assert received.read_bytes() == replacement.read_bytes()
        assert all("完了" in by_id(states["copied"], number)["title"] for number in range(1, 5))
        assert "失敗" in by_id(states["copied"], 5)["title"] and "除外 1件" in by_id(states["copied"], 5)["summary"]
        assert "bytes" in states["copied"]["job_results"][0]
        result = faults.run(cli, endpoint, work, ["ls", uri, "--recursive", "--json"], 0)
        assert rows(states["listing"]) == [entry["uri"] for entry in json.loads(result.stdout)]
        assert set(rows(states["listing"])) == {uri + "input/a.bin", uri + "clone.bin"}
        assert len(states["detail"]["details"]) == 10
        assert states["selected-form"]["form"]["source"] == uri + "clone.bin"
    finally:
        try:
            result = faults.run(cli, endpoint, work, ["rm", uri, "--recursive", "--auto-approve"], 0)
            assert all(line.startswith(b'remove "' + uri.encode()) for line in result.stdout.splitlines())
        except AssertionError as error:
            if "no targets" not in str(error):
                raise
    return runner.results


def copy_confirmation(binary, images, work):
    source = work / "source"
    source.write_bytes(b"xyz")
    (work / "config").write_text("")
    uri = "s3://bucket/existing"

    def route(request, _):
        if request["method"] == "HEAD":
            return faults.head(3, ETag='"original"')
        assert request["method"] == "PUT" and request["headers"] == {"if-match": '"original"'}, request
        return faults.response(headers={"ETag": '"updated"'})

    with faults.fixture(route) as (state, endpoint):
        runner = Runner(binary, work, images, endpoint)
        actions = form(1, source=str(source), destination=uri) + [
            wait_jobs(active=1, confirm=1), action("wait_results", count=1), shot("confirm"),
            action("job_reply", approved=False), wait_jobs(active=0, confirm=0), shot("skipped"),
            action("jobs_close"),
        ]
        actions += form(1, source=str(source), destination=uri) + [
            wait_jobs(active=1, confirm=1), action("wait_results", count=1),
            action("job_reply", approved=True), wait_jobs(active=0, confirm=0), shot("overwritten"),
        ]
        states = runner.run("copy-confirmation", actions)
        assert "判定不能 1件" in by_id(states["confirm"], 1)["confirmation"]
        assert uri in states["confirm"]["job_results"][0]
        assert "完了" in by_id(states["skipped"], 1)["title"]
        assert "スキップ 同一 0件 / 判定不能 1件" in by_id(states["skipped"], 1)["summary"]
        assert "コピー 1件" in by_id(states["overwritten"], 2)["summary"]
        assert [request["method"] for request in state.seen] == ["HEAD", "HEAD", "PUT", "HEAD"]
    return runner.results


def delete_and_cancel(binary, images, work):
    uri = "s3://bucket/same"

    def route(request, _):
        if request["method"] == "HEAD":
            return faults.response(headers={"Content-Length": "7"}, hang=True)
        assert request["method"] == "DELETE", request
        return faults.response(204)

    (work / "config").write_text("")
    with faults.fixture(route) as (state, endpoint):
        runner = Runner(binary, work, images, endpoint)
        actions = form(2, source=uri) + [wait_jobs(count=1, active=1)]
        actions += form(2, source=uri) + [wait_jobs(count=2, active=2)]
        actions += form(2, source=uri) + [action("wait_form"), shot("full"), action("form_close")]
        actions += [wait_jobs(confirm=2), shot("confirm"), action("job_select", id="1"),
                    action("key", value="escape"), wait_jobs(active=1, confirm=1), shot("refused"),
                    action("job_select", id="2"), action("click", x=980, y=633),
                    wait_jobs(active=0), action("job_page", direction=0), action("wait_results", count=1), shot("deleted")]

        def release(process, report):
            wait_state(process, report, "full", timeout=35)
            assert len(state.seen) == 2 and all(req["method"] == "HEAD" for req in state.seen)
            state.release.set()

        shots = runner.run("overlapping-deletes", actions, coordinate=release)
        assert shots["full"]["form"]["source"] == uri and "実行枠" in shots["full"]["form"]["error"]
        assert shots["confirm"]["jobs_open"] and "1件 · 合計 7 bytes" in by_id(shots["confirm"], 1)["confirmation"]
        assert shots["confirm"]["job_remote_log"] == "S3 SDK（直近）  HeadObject  s3://bucket/same"
        assert "拒否" in by_id(shots["refused"], 1)["title"]
        assert "削除 1件" in by_id(shots["deleted"], 2)["summary"]
        assert shots["deleted"]["job_remote_log"] == ""
        assert sum(request["method"] == "DELETE" for request in state.seen) == 1
        return runner.results


def delete_pages(binary, images, work):
    prefix = "p/"
    keys = [f"{prefix}{index:02}" for index in range(66)]
    body = listing([(key, 2) for key in keys] + [("p/ignored.tmp", 4)])

    def route(request, _):
        url = urllib.parse.urlsplit(request["path"])
        if faults.request_kind(request) == "list":
            if urllib.parse.parse_qs(url.query)["prefix"][0] == "partial/":
                return faults.response(body=listing([("partial/01", 1), ("partial/02", 1)]))
            return faults.response(body=body)
        assert request["method"] == "DELETE", request
        if url.path == "/bucket/partial/02":
            return faults.error(503)
        return faults.response(204)

    (work / "config").write_text("ignore=['*.tmp']\n")
    with faults.fixture(route) as (state, endpoint):
        runner = Runner(binary, work, images, endpoint)
        actions = form(2, source="s3://bucket/p", recursive=True) + [
            wait_jobs(confirm=1), shot("recursive-confirmation"), action("job_cancel"),
            wait_jobs(active=0), shot("cancelled"), action("jobs_close"),
        ]
        actions += form(2, source="s3://bucket/p", recursive=True) + [
            wait_jobs(confirm=1), action("job_reply", approved=True),
            wait_jobs(active=0), action("wait_results", count=64), shot("first-page"),
            action("job_page", direction=1), action("wait_results", count=2), shot("last-page"),
            action("jobs_close"),
        ]
        actions += form(2, source="s3://bucket/partial", recursive=True) + [
            wait_jobs(confirm=1), action("job_reply", approved=True),
            wait_jobs(active=0), action("wait_results", count=1), shot("unknown-result"),
        ]
        views = runner.run("delete-pages", actions)
        assert "66件 · 合計 132 bytes" in by_id(views["recursive-confirmation"], 1)["confirmation"]
        assert "取消済み" in by_id(views["cancelled"], 1)["title"]
        deleted = [urllib.parse.urlsplit(request["path"]).path for request in state.seen if request["method"] == "DELETE"]
        assert deleted == ["/bucket/" + key for key in keys] + ["/bucket/partial/01", "/bucket/partial/02"], deleted
        assert "s3://bucket/p/00" in views["first-page"]["job_results"][0]
        assert "s3://bucket/p/65" in views["last-page"]["job_results"][-1]
        assert "成否不明" in by_id(views["unknown-result"], 3)["problem"]
        assert "s3://bucket/partial/01" in views["unknown-result"]["job_results"][0]
        return runner.results


def restore_selection(binary, images, work):
    (work / "config").write_text("")
    cold = [("p/one", 6), ("p/folder/two", 7), ("p/folder/sub/three", 8)]

    def route(request, _):
        url = urllib.parse.urlsplit(request["path"])
        if request["method"] == "GET":
            prefix = urllib.parse.parse_qs(url.query).get("prefix", [""])[0]
            return faults.response(body=listing([(key, size) for key, size in cold if key.startswith(prefix)]).replace(b">STANDARD<", b">DEEP_ARCHIVE<"))
        if request["method"] == "HEAD":
            return faults.head(6, **{"x-amz-storage-class": "STANDARD" if url.path.endswith("/ineligible") else "DEEP_ARCHIVE"})
        assert request["method"] == "POST" and "restore" in url.query, request
        return faults.response(202)

    with faults.fixture(route) as (state, endpoint):
        runner = Runner(binary, work, images, endpoint)
        actions = form(4, source="s3://bucket/p", recursive=True) + [wait_jobs(count=1, active=0), shot("accepted-index"), action("reload"), idle()]
        actions += [select(0, "s3://bucket", "root"), select(1, "s3://bucket/p/"),
                    action("mark_uri", column=2, uri="s3://bucket/p/one", kind="object"),
                    action("mark_uri", column=2, uri="s3://bucket/p/folder/", kind="directory"),
                    action("form", kind=3), action("restore_add", marked=True), action("restore_edit", index=1, depth="1"),
                    action("form_values", source="s3://bucket/p/one", duration="7d"), action("restore_add"), shot("bulk-form"),
                    action("form_submit"), wait_jobs(active=0, count=2), action("jobs"), action("job_select", id="2"),
                    action("wait_results", count=2), shot("restore-accepted"), action("jobs_close")]
        actions += [action("form", kind=3), action("form_values", source="s3://bucket/ineligible", duration="7d"),
                    action("restore_add"), action("form_submit"), wait_jobs(active=0, count=3), shot("restore-rejected")]
        actions += [
            action("click", x=245, y=126), shot("checked-restore-form"),
            action("selection_fields", duration="7d"), action("selection_submit"),
            wait_jobs(active=0, count=4), shot("checked-restore-accepted"),
        ]
        states = runner.run("restore-selection", actions)
        assert not rows(states["accepted-index"])
        assert states["bulk-form"]["form"]["restore"][1]["depth"] == "1"
        assert "復元受付 2件" in by_id(states["restore-accepted"], 2)["summary"]
        assert all("7日 · Bulk" in row for row in states["restore-accepted"]["job_results"])
        assert "失敗" in by_id(states["restore-rejected"], 3)["title"]
        assert states["checked-restore-form"]["form"]["kind"] == 5
        assert "復元受付 3件" in by_id(states["checked-restore-accepted"], 4)["summary"]
        posts = [urllib.parse.urlsplit(request["path"]).path for request in state.seen if request["method"] == "POST"]
        assert posts == ["/bucket/p/one", "/bucket/p/folder/two",
                         "/bucket/p/one", "/bucket/p/folder/sub/three", "/bucket/p/folder/two"], posts
        return runner.results


def copy_retry(binary, images, work):
    source = work / "retry"
    source.write_bytes(b"abc")
    (work / "config").write_text("[copy]\nretry-count=1\n")

    def route(request, state):
        if request["method"] == "HEAD":
            return faults.response(403 if request["path"].startswith("/bucket/permission") else 404)
        uploads = [r for r in state.seen if r["method"] == "PUT"]
        return faults.error(503) if len(uploads) == 1 else faults.response(headers={"ETag": '"written"'})

    results = []
    for retry_count in [0, 1]:
        with faults.fixture(route) as (state, endpoint):
            runner = Runner(binary, work, images, endpoint)
            states = runner.run(f"retry-{retry_count}", form(1, source=str(source), destination="s3://bucket/retry")
                                + [wait_jobs(count=1, active=0), shot("finished")]
                                + form(1, source=str(source), destination="s3://bucket/permission")
                                + [wait_jobs(count=2, active=0), shot("permission")], extra=("--retry-count", str(retry_count)))
            assert ("完了" in by_id(states["finished"], 1)["title"]) == bool(retry_count), states["finished"]["jobs"]
            assert len([req for req in state.seen if req["method"] == "PUT"]) == 1 + retry_count
            assert len([req for req in state.seen if req["path"].startswith("/bucket/permission")]) == 1
            assert "失敗" in by_id(states["permission"], 2)["title"]
            results += runner.results
    return results


def parallel_copy(binary, images, work):
    local = work / "payload"
    local.write_bytes(b"a" * (4 * 1024 * 1024))
    (work / "config").write_text("")

    def route(request, state):
        if request["method"] == "HEAD":
            return faults.response(404)
        assert request["method"] == "PUT"
        return faults.response(headers={"ETag": '"written"'}, hang=True)

    with faults.fixture(route) as (state, endpoint):
        prefix = ("/usr/bin/time", "-l") if platform.system() == "Darwin" else ()
        runner = Runner(binary, work, images, endpoint, command_prefix=prefix)
        actions = form(1, source=str(local), destination="s3://bucket/one") + [wait_jobs(count=1, active=1)]
        actions += form(1, source=str(local), destination="s3://bucket/two") + [wait_jobs(count=2, active=2)]
        actions += form(1, source=str(local), destination="s3://bucket/three") + [wait_jobs(count=3, active=3)]
        actions += form(1, source=str(local), destination="s3://bucket/four") + [action("wait_form"), shot("parallel-full"), action("form_close")]
        actions += [action("jobs"), action("job_select", id="1"),
                    action("wait_remote_log", value="S3 SDK  PutObject  s3://bucket/one"), shot("sdk-first"),
                    action("job_select", id="2"),
                    action("wait_remote_log", value="S3 SDK  PutObject  s3://bucket/two"), shot("sdk-second"),
                    action("jobs_close")]
        actions += [action("settings"), shot("parallel-settings"), action("cancel_settings")]
        actions += form(0) + [action("wait_form"), shot("parallel-local"), wait_jobs(active=0), shot("parallel-done")]

        def release(process, report):
            wait_state(process, report, "parallel-local", timeout=35)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and sum(req["method"] == "PUT" for req in state.seen) < 3:
                time.sleep(.03)
            sent = [req for req in state.seen if req["method"] == "PUT"]
            assert len(sent) == 3 and all(req["length"] >= local.stat().st_size for req in sent), sent
            state.release.set()

        states = runner.run("parallel-copy", actions, coordinate=release, extra=("--operation-jobs", "3"))
        assert "実行枠" in states["parallel-full"]["form"]["error"]
        assert len(states["parallel-full"]["jobs"]) == 3
        assert states["parallel-settings"]["settings_open"] and states["parallel-settings"]["active_count"] == 3
        assert states["parallel-local"]["active_count"] == 3 and not rows(states["parallel-local"])
        assert states["sdk-first"]["job_remote_log"] == "S3 SDK  PutObject  s3://bucket/one"
        assert states["sdk-second"]["job_remote_log"] == "S3 SDK  PutObject  s3://bucket/two"
        assert all("完了" in by_id(states["parallel-done"], number)["title"] for number in [1, 2, 3])
        if prefix:
            assert runner.results[0]["peak_rss_bytes"] > 0
        return runner.results


def large_listing(binary, images, work):
    (work / "config").write_text("ignore=['*.tmp']\n")
    seed(work / "index.db", [(f"p/file-{n:04}", n) for n in range(300)] + [("p/skip.tmp", 0)])
    with faults.fixture(lambda request, _: faults.error(500)) as (state, endpoint):
        runner = Runner(binary, work, images, network_trap=endpoint)
        actions = form(0, source="s3://bucket/p", recursive=True, depth="1") + [action("wait_form"), shot("page-one")]
        actions += [action("sort", terms=[5]), idle(), shot("page-sorted")]
        states = runner.run("large-local-listing", actions)
        assert states["page-one"]["columns"][0]["count"] == 300
        assert rows(states["page-one"])[0].endswith("file-0000")
        assert rows(states["page-sorted"])[0].endswith("file-0299")
        assert all(view["row_cache_bytes"] <= 32 * 1024 * 1024 for view in states.values())
        assert not state.seen
        return runner.results


def managed_index(binary, images, work):
    (work / "config").write_text("")
    location = "s3://index-bucket/index.db"
    local = work / "downloaded"
    with index_files.fixture() as (state, endpoint):
        state["put_error"] = 412
        runner = Runner(binary, work, images, endpoint)
        actions = form(1, source="s3://bucket/source", destination=str(local)) + [wait_jobs(active=0, count=1), shot("warning")]
        actions += form(1, source=location, destination=str(work / "blocked")) + [wait_jobs(active=0, count=2), shot("protected")]
        actions += form(4, source="s3://bucket/p", recursive=True) + [wait_jobs(active=0, count=3), shot("index-failed")]
        states = runner.run("managed-index", actions, index=location)
        assert local.read_bytes() == b"x"
        assert "完了" in by_id(states["warning"], 1)["title"] and "412" in by_id(states["warning"], 1)["diagnostics"]
        protected = by_id(states["protected"], 2)
        assert "失敗" in protected["title"] and "active index" in protected["problem"] and not (work / "blocked").exists()
        assert "失敗" in by_id(states["index-failed"], 3)["title"] and "412" in by_id(states["index-failed"], 3)["problem"]
        assert all(request["path"].startswith("/index-bucket/index.db") for request in state["seen"] if request["method"] == "PUT")
        return runner.results


def protected_index_routes(binary, images, work):
    location = "s3://index-bucket/index.db"
    local = work / "source"
    local.write_bytes(b"x")
    (work / "config").write_text("")

    def route(request, _):
        assert urllib.parse.urlsplit(request["path"]).path == "/index-bucket/index.db", request
        if request["method"] == "HEAD":
            return faults.head(1, **{"x-amz-storage-class": "DEEP_ARCHIVE"})
        assert request["method"] == "GET", request
        return faults.response(404)

    with faults.fixture(route) as (state, endpoint):
        runner = Runner(binary, work, images, endpoint)
        actions = form(1, source=location, destination=str(work / "download"))
        actions += [wait_jobs(count=1, active=0)]
        actions += form(1, source=str(local), destination=location)
        actions += [wait_jobs(count=2, active=0)]
        actions += form(2, source=location) + [wait_jobs(count=3, active=0)]
        actions += [
            action("form", kind=3), action("form_values", source=location, duration="7d"),
            action("restore_add"), action("form_submit"), wait_jobs(count=4, active=0), shot("protected"),
        ]
        views = runner.run("protected-index-routes", actions, index=location)
        assert not (work / "download").exists()
        for job in views["protected"]["jobs"]:
            assert "失敗" in job["title"] and "active index" in job["problem"], job
        assert all(request["method"] in {"GET", "HEAD"} for request in state.seen)
        return runner.results


def main():
    parser = argparse.ArgumentParser()
    for flag in ["binary", "cli", "report", "screenshots"]:
        parser.add_argument("--" + flag, type=pathlib.Path, required=True)
    args = parser.parse_args()
    args.screenshots.mkdir(parents=True, exist_ok=True)
    binary, cli = args.binary.resolve(), args.cli.resolve()
    results = []
    cases = [lambda work: copy_roundtrip(binary, cli, args.screenshots, work),
             lambda work: copy_confirmation(binary, args.screenshots, work),
             lambda work: delete_and_cancel(binary, args.screenshots, work),
             lambda work: delete_pages(binary, args.screenshots, work),
             lambda work: restore_selection(binary, args.screenshots, work),
             lambda work: copy_retry(binary, args.screenshots, work),
             lambda work: parallel_copy(binary, args.screenshots, work),
             lambda work: large_listing(binary, args.screenshots, work),
             lambda work: managed_index(binary, args.screenshots, work),
             lambda work: protected_index_routes(binary, args.screenshots, work)]
    for case in cases:
        with tempfile.TemporaryDirectory(prefix="archive-gui-actions-") as path:
            results.extend(case(pathlib.Path(path).resolve()))
    report = {"passed": len(results), "cases": results, "real_aws_requests": 0}
    args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps({"passed": len(results), "real_aws_requests": 0}))


if __name__ == "__main__":
    main()
