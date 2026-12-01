"""Copy decisions on the real CLI against a controllable loopback S3."""
import argparse
import base64
import fcntl
import os
import pathlib
import signal
import subprocess
import tempfile
import time
from urllib.parse import urlsplit
import zlib

import faults
from cli_contract import full_pipe
from progress_terminal import Terminal


def object_head(data, etag='"original"', *, checksum=True, archived=False, mtime=None):
    headers = {"ETag": etag}
    if checksum:
        headers.update({
            "x-amz-checksum-type": "FULL_OBJECT",
            "x-amz-checksum-crc32": base64.b64encode(zlib.crc32(data).to_bytes(4, "big")).decode(),
        })
    if archived:
        headers["x-amz-storage-class"] = "DEEP_ARCHIVE"
    if mtime:
        headers.update({"x-amz-meta-private-archive-version": "1", "x-amz-meta-private-archive-mtime": mtime})
    return faults.head(len(data), **headers)


def local_to_remote(binary, work):
    directory = work / "source"
    directory.mkdir()
    for name, data in {"same": b"now", "changed": b"new", "unknown": b"new", "added": b"new"}.items():
        (directory / name).write_bytes(data)
    config = work / "config"
    config.write_text("")
    stored = {"same": b"now", "changed": b"old", "unknown": b"old"}

    def route(request, _):
        name = urlsplit(request["path"]).path.rsplit("/", 1)[-1]
        if request["method"] == "HEAD":
            if name not in stored:
                return faults.response(404)
            return object_head(stored[name], checksum=name != "unknown")
        assert request["method"] == "PUT", request
        assert request["headers"] == ({"if-match": '"original"'} if name in stored else {"if-none-match": "*"}), request
        stored[name] = b"new"
        return faults.response(headers={"ETag": '"original"'})

    args = ["cp", str(directory), "s3://bucket/dest/", "-r"]
    with faults.fixture(route) as (state, endpoint):
        blocked = faults.run(binary, endpoint, work, args, 1)
        assert b'dest/unknown" (comparable whole-file checksum unavailable)' in blocked.stderr
        assert b"--on-unknown" in blocked.stderr and not blocked.stdout
        assert len(state.seen) == 4 and all(req["method"] == "HEAD" for req in state.seen)
        result = faults.run(binary, endpoint, work, [*args, "--on-unknown", "skip"], 0)
        assert len(result.stdout.splitlines()) == 2 and b"copy skipped: 1 same, 1 unknown" in result.stderr
        assert stored["changed"] == stored["added"] == b"new"
        assert stored["unknown"] == b"old" and stored["same"] == b"now"
        only_same = faults.run(binary, endpoint, work, ["cp", str(directory / "same"), "s3://bucket/dest/same"], 0)
        assert not only_same.stdout and b"copy skipped: 1 same, 0 unknown" in only_same.stderr
        assert config.read_text() == ""


def configured_mtime(binary, work):
    source = work / "source"
    source.write_bytes(b"new")
    os.utime(source, ns=(1_700_000_000_123_456_000,) * 2)
    config = work / "config"
    config.write_text('[copy]\nmatch = "mtime"\non-same = "skip"\n')

    def route(request, _):
        if request["method"] == "HEAD":
            return object_head(b"old", mtime="2023-11-14T22:13:20.123456Z")
        assert request["method"] == "PUT" and request["headers"]["if-match"] == '"original"'
        return faults.response(headers={"ETag": '"updated"'})

    args = ["cp", str(source), "s3://bucket/dest"]
    with faults.fixture(route) as (state, endpoint):
        result = faults.run(binary, endpoint, work, args, 0)
        assert not result.stdout and len(state.seen) == 1, result.stderr
        result = faults.run(binary, endpoint, work, [*args, "--match", "mtime-and-checksum"], 0)
        assert b"copy " in result.stdout and any(request["method"] == "PUT" for request in state.seen)
        assert 'match = "mtime"' in config.read_text()


def archived_match(binary, work):
    local = work / "local"
    local.write_bytes(b"body")
    (work / "config").write_text("")

    def route(request, _):
        assert request["method"] == "HEAD", request
        return object_head(b"body", archived=True)

    with faults.fixture(route) as (state, endpoint):
        for destination in (str(local), "s3://bucket/archived-match"):
            run = faults.run(binary, endpoint, work, ["cp", "s3://bucket/deep", destination], 0)
            assert not run.stdout and b"copy skipped: 1 same, 0 unknown" in run.stderr
        assert len(state.seen) == 3
        run = faults.run(binary, endpoint, work, ["cp", "s3://bucket/deep", str(work / "absent")], 1)
        assert b"source is archived or restoring" in run.stderr


def interactive(binary, work):
    source = work / "source"
    source.mkdir()
    for name in ("same", "unknown", "added"):
        (source / name).write_bytes(b"xyz")
    (work / "config").write_text("")
    added = False
    race = False

    def route(request, _):
        name = urlsplit(request["path"]).path.rsplit("/", 1)[-1]
        nonlocal added
        if request["method"] == "HEAD":
            if name == "added" and not added:
                return faults.response(404)
            return object_head(b"xyz", checksum=name != "unknown")
        assert request["method"] == "PUT", request
        if race:
            assert request["headers"] == {"if-match": '"original"'}
            return faults.response(412, b"<Error><Code>PreconditionFailed</Code></Error>")
        assert name == "added", request
        added = True
        return faults.response(headers={"ETag": '"original"'})

    args = ["cp", str(source), "s3://bucket/dest/", "-r", "--on-same", "ask"]
    with faults.fixture(route) as (state, endpoint):
        terminal = Terminal(binary, endpoint, work, args)
        try:
            lines = terminal.wait_for(lambda rows: any("Type overwrite or skip" in line for line in rows))
            assert any('dest/same" (same file)' in line for line in lines)
            assert any('dest/unknown" (comparable whole-file checksum unavailable)' in line for line in lines)
            assert len(state.seen) == 3 and all(req["method"] == "HEAD" for req in state.seen)
            os.write(terminal.master, b"skip\n")
            lines = terminal.finish()
            assert any("1 same, 1 unknown" in line for line in lines)
            assert [urlsplit(request["path"]).path for request in state.seen if request["method"] == "PUT"] == ["/bucket/dest/added"]
        finally:
            terminal.close()
        race = True
        run = faults.run(binary, endpoint, work,
                         ["cp", str(source / "same"), "s3://bucket/dest/same", "--on-same", "overwrite"], 1)
        assert not run.stdout and b"changed after preflight" in run.stderr


def blocked_confirmation_output(binary, work):
    source = work / "source"
    source.write_bytes(b"xyz")
    (work / "config").write_text("")
    reader, writer, flags, _ = full_pipe()
    try:
        with faults.fixture(lambda req, _: object_head(b"xyz", checksum=False)) as (state, endpoint):
            command = faults.command(binary, endpoint, work, ["cp", str(source), "s3://bucket/dest"])
            process = subprocess.Popen(
                command, cwd=work, env=faults.environment(work),
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=writer,
            )
            try:
                until = time.monotonic() + 15
                while not state.seen and time.monotonic() < until:
                    assert process.poll() is None
                    time.sleep(.02)
                assert state.seen and process.poll() is None
                time.sleep(.3)
                process.send_signal(signal.SIGINT)
                stdout, _ = process.communicate(timeout=15)
                assert process.returncode == 130 and not stdout
                assert [request["method"] for request in state.seen] == ["HEAD"]
                assert fcntl.fcntl(writer, fcntl.F_GETFL) == flags
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
    finally:
        os.close(writer)
        os.close(reader)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory(prefix="copy-policy-") as root:
        for case in (local_to_remote, configured_mtime, archived_match, interactive, blocked_confirmation_output):
            work = pathlib.Path(root) / case.__name__
            work.mkdir()
            case(binary, work)
            print(case.__name__)


if __name__ == "__main__":
    main()
