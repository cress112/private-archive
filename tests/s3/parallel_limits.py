"""Exercise runtime concurrency limits against a loopback S3 fixture."""
import argparse
import contextlib
import pathlib
import subprocess
import tempfile
import threading
import time
import urllib.parse

import faults
from reconcile import listing


@contextlib.contextmanager
def start(binary, endpoint, work, args, *release_on_exit):
    process = subprocess.Popen(
        faults.command(binary, endpoint, work, args), cwd=work,
        env=faults.environment(work), stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    try:
        yield process
    finally:
        for event in release_on_exit:
            event.set()
        if process.poll() is None:
            process.kill()
            process.wait()


def hold_window(process, state, method, expected, release):
    def requests():
        with state.lock:
            return [request for request in state.seen if request["method"] == method]

    deadline = time.monotonic() + 20
    while len(requests()) < expected and time.monotonic() < deadline:
        assert process.poll() is None, process.communicate()
        time.sleep(.02)
    time.sleep(.2)
    observed = requests()
    assert len(observed) == expected, (method, expected, observed)
    release.set()


def copies(binary, work, options, preflights, writes):
    directory = work / "source"
    directory.mkdir()
    for n in range(5):
        (directory / str(n)).write_bytes(b"data")
    (work / "config").write_text("")
    head_release, put_release = threading.Event(), threading.Event()
    uploaded = set()

    def route(request, _state):
        path = request["path"]
        if request["method"] == "HEAD":
            assert head_release.wait(25)
            return faults.head(4, ETag='"written"') if path in uploaded else faults.response(404)
        assert request["method"] == "PUT", request
        assert put_release.wait(25)
        uploaded.add(path)
        return faults.response(headers={"ETag": '"written"'})

    with faults.fixture(route) as (state, endpoint), start(
        binary, endpoint, work, ["cp", str(directory), "s3://bucket/target/", "-r", *options],
        head_release, put_release,
    ) as process:
        hold_window(process, state, "HEAD", preflights, head_release)
        hold_window(process, state, "PUT", writes, put_release)
        stdout, stderr = process.communicate(timeout=25)
        assert process.returncode == 0, stderr.decode()
        assert len(uploaded) == len(stdout.splitlines()) == 5, stdout
        assert (work / "config").read_text() == ""


def multipart_move(binary, work, writes):
    size = 641 * 1024 * 1024
    (work / "config").write_text("")
    release = threading.Event()
    keys = {"/bucket/source": '"original"'}
    parts = set()

    def route(request, _state):
        url = urllib.parse.urlsplit(request["path"])
        query = urllib.parse.parse_qs(url.query, keep_blank_values=True)
        method = request["method"]
        if method == "HEAD":
            if url.path not in keys:
                return faults.response(404)
            return faults.head(size, ETag=keys[url.path], **{"x-amz-storage-class": "STANDARD"})
        if method == "PUT":
            assert request["copy"] and release.wait(25), request
            part = query["partNumber"][0]
            parts.add(part)
            return faults.response(body=f'<CopyPartResult><ETag>"part-{part}"</ETag></CopyPartResult>'.encode())
        if method == "POST" and "uploads" in query:
            return faults.response(body=b"<InitiateMultipartUploadResult><UploadId>move</UploadId></InitiateMultipartUploadResult>")
        if method == "POST" and "uploadId" in query:
            assert parts == {str(n) for n in range(1, 7)}, parts
            keys[url.path] = '"verified"'
            return faults.response(body=b'<CompleteMultipartUploadResult><ETag>"verified"</ETag></CompleteMultipartUploadResult>')
        assert method == "DELETE" and "/bucket/destination" in keys, request
        assert request["headers"]["if-match"] == keys.pop(url.path)
        return faults.response(204)

    with faults.fixture(route) as (state, endpoint), start(
        binary, endpoint, work, ["mv", "s3://bucket/source", "s3://bucket/destination", "--s3-write-jobs", str(writes)],
        release,
    ) as process:
        hold_window(process, state, "PUT", writes, release)
        stdout, stderr = process.communicate(timeout=25)
        assert process.returncode == 0 and b"move " in stdout, stderr.decode()
        assert set(keys) == {"/bucket/destination"}


def overlapping_copies(binary, work):
    (work / "config").write_text("")
    head_release, put_release = threading.Event(), threading.Event()
    sources = [f"source/{n}" for n in range(3)]
    keys = set(sources)

    def route(request, _state):
        url = urllib.parse.urlsplit(request["path"])
        key = url.path.removeprefix("/bucket/")
        match request["method"]:
            case "GET":
                assert "list-type=2" in url.query, request
                return faults.response(body=listing(sources))
            case "HEAD":
                assert head_release.wait(25)
                return faults.head(1, ETag='"data"') if key in keys else faults.response(404)
            case "PUT":
                assert request["copy"] and put_release.wait(25), request
                keys.add(key)
                return faults.response(body=b'<CopyObjectResult><ETag>"data"</ETag></CopyObjectResult>')
        raise AssertionError(request)

    args = ["cp", "s3://bucket/source/", "s3://bucket/source/child/", "-r", "--jobs", "3", "--preflight-jobs", "3"]
    with faults.fixture(route) as (state, endpoint), start(binary, endpoint, work, args, head_release, put_release) as process:
        hold_window(process, state, "HEAD", 1, head_release)
        hold_window(process, state, "PUT", 1, put_release)
        stdout, stderr = process.communicate(timeout=25)
        assert process.returncode == 0 and len(stdout.splitlines()) == 3, stderr.decode()
        assert keys == {*sources, *(f"source/child/{n}" for n in range(3))}


def invalid_limits(binary, work):
    config = work / "config"
    config.write_text("")
    cp = ["cp", str(work / "source"), "s3://bucket/target"]
    with faults.fixture(lambda request, _: faults.error(500)) as (state, endpoint):
        for flag, value in [("--jobs", "0"), ("--parallel-count", "11"), ("--preflight-jobs", "33"), ("--s3-write-jobs", "x")]:
            faults.run(binary, endpoint, work, [*cp, flag, value], 2)
        faults.run(binary, endpoint, work, ["mv", "s3://bucket/source", "s3://bucket/target", "--s3-write-jobs", "11"], 2)
        config.write_text("[copy]\njobs = 3\n")
        faults.run(binary, endpoint, work, cp, 2)
        assert not state.seen


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    binary = parser.parse_args().binary.resolve()
    cases = [
        lambda work: copies(binary, work, ["--jobs", "3", "--preflight-jobs", "4"], 4, 3),
        lambda work: copies(binary, work, ["--jobs", "1", "--preflight-jobs", "3"], 3, 1),
        lambda work: copies(binary, work, ["--parallel-count", "4", "--preflight-jobs", "1", "--s3-write-jobs", "2"], 1, 2),
        lambda work: copies(binary, work, ["--jobs", "5", "--preflight-jobs", "5", "--s3-write-jobs", "5"], 5, 5),
        lambda work: multipart_move(binary, work, 2),
        lambda work: multipart_move(binary, work, 5),
        lambda work: overlapping_copies(binary, work),
        lambda work: invalid_limits(binary, work),
    ]
    for case in cases:
        with tempfile.TemporaryDirectory(prefix="archive-parallel-") as directory:
            case(pathlib.Path(directory))
    print("copy preflight, file and S3 write limits, overlap ordering, multipart move and input validation passed")
