"""Exercise in-place terminal progress with delayed multipart acknowledgements."""
import argparse
import errno
import fcntl
import os
import pathlib
import pty
import re
import select
import struct
import subprocess
import tempfile
import termios
import threading
import time
import urllib.parse

import faults
from reconcile import listing

FILE_SIZE = 17 * 1024 * 1024
NAMES = "ABCDE"
ACTIVE = re.compile(r'^"[^"]+/([A-E])" .*\b94%$')


class Terminal:
    def __init__(self, binary, endpoint, work, args):
        self.master, slave = pty.openpty()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 180, 0, 0))
            env = faults.environment(work)
            env["TERM"] = "xterm-256color"
            self.process = subprocess.Popen(
                faults.command(binary, endpoint, work, args),
                cwd=work, env=env, stdin=slave, stdout=slave, stderr=slave,
            )
        finally:
            os.close(slave)
        self.data = bytearray()

    def read(self, timeout):
        if not select.select([self.master], [], [], timeout)[0]:
            return
        try:
            self.data.extend(os.read(self.master, 65536))
        except OSError as error:
            if error.errno != errno.EIO:
                raise

    def screen(self):
        lines = [""]
        cursor = 0
        for token in re.split(r"(\x1b\[[0-9]+F|\x1b\[J|\r|\n)", self.data.decode(errors="replace")):
            if token == "\n":
                cursor += 1
                if cursor == len(lines):
                    lines.append("")
            elif token == "\x1b[J":
                lines[cursor:] = [""]
            elif token.startswith("\x1b[") and token.endswith("F"):
                cursor = max(0, cursor - int(token[2:-1]))
            elif token != "\r":
                lines[cursor] += token
        return [line for line in lines if line]

    def wait_for(self, predicate):
        until = time.monotonic() + 30
        while time.monotonic() < until:
            self.read(0.05)
            lines = self.screen()
            if predicate(lines):
                return lines
            if self.process.poll() is not None:
                break
        raise AssertionError(self.data.decode(errors="replace"))

    def finish(self):
        deadline = time.monotonic() + 40
        while self.process.poll() is None and time.monotonic() < deadline:
            self.read(0.05)
        for _ in range(5):
            self.read(0.02)
        assert self.process.poll() == 0, self.data.decode(errors="replace")
        return self.screen()

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        os.close(self.master)


def run(binary, work):
    (work / "config").write_text("ignore = ['*.skip']\n")
    source = work / "source"
    source.mkdir()
    for name in NAMES:
        with (source / name).open("wb") as file:
            file.truncate(FILE_SIZE)
    (source / "ignore.skip").write_bytes(b"excluded")
    acknowledged = {name: threading.Event() for name in NAMES}
    heads = threading.Event()
    deleting = threading.Event()
    committed = set()

    def route(request, state):
        url = urllib.parse.urlsplit(request["path"])
        name = url.path.rsplit("/", 1)[-1]
        args = urllib.parse.parse_qs(url.query, keep_blank_values=True)
        assert name in NAMES, request
        method = request["method"]
        if method == "HEAD":
            assert heads.wait(30), name
            return faults.head(FILE_SIZE, ETag='"object"') if name in committed else faults.response(404)
        if method == "POST" and "uploads" in args:
            return faults.response(body=f"<InitiateMultipartUploadResult><UploadId>{name}</UploadId></InitiateMultipartUploadResult>".encode())
        if method == "PUT" and "partNumber" in args:
            part = args["partNumber"][0]
            if part == "2":
                assert acknowledged[name].wait(30), name
            return faults.response(headers={"ETag": f'"part-{part}"'})
        if method == "POST" and "uploadId" in args:
            committed.add(name)
            return faults.response(body=b'<CompleteMultipartUploadResult><ETag>"object"</ETag></CompleteMultipartUploadResult>')
        if method == "DELETE":
            assert deleting.wait(30), name
            committed.remove(name)
            return faults.response(204)
        raise AssertionError(request)

    with faults.fixture(route) as (_, endpoint):
        terminal = Terminal(binary, endpoint, work, ["cp", str(source), "s3://bucket/p/", "-r"])
        try:
            planning = terminal.wait_for(lambda lines: lines and lines[-1].startswith("S3 SDK  HeadObject  s3://bucket/p/"))
            assert planning[-2] == "progress: resolving targets"
            heads.set()
            def running(lines):
                return [match[1] for line in lines if (match := ACTIVE.fullmatch(line))]
            initial = terminal.wait_for(lambda lines: (
                len(running(lines)) == 2 and lines[-2].startswith("progress: 0/5")
                and lines[-1].startswith("S3 SDK  UploadPart  s3://bucket/p/")
            ))
            first, second = running(initial)
            acknowledged[second].set()
            following = terminal.wait_for(lambda lines: (
                len(running(lines)) == 2 and lines[-2].startswith("progress: 1/5")
                and lines[-1].startswith("S3 SDK  UploadPart  s3://bucket/p/")
                and len([line for line in lines if line.startswith("copy ")]) == 1
            ))
            first_active, finished, third_active, footer, sdk = following[-5:]
            assert ACTIVE.fullmatch(first_active)[1] == first
            assert f"s3://bucket/p/{second}\"" in finished
            assert ACTIVE.fullmatch(third_active)[1] not in (first, second)
            assert footer == "progress: 1/5 [##--------]"
            assert sdk.rsplit("/", 1)[-1] in (first, ACTIVE.fullmatch(third_active)[1]), following
            for event in acknowledged.values():
                event.set()
            final = terminal.finish()
            assert final[-1] == "progress: 5/5 [##########]", final
            assert len([line for line in final if line.startswith("copy ")]) == 5, final
            assert all(not line.startswith("S3 SDK") for line in final), final
        finally:
            heads.set()
            for event in acknowledged.values():
                event.set()
            terminal.close()

        terminal = Terminal(binary, endpoint, work, ["rm", "s3://bucket/p/A"])
        try:
            terminal.wait_for(lambda lines: any("Type yes to continue:" in line for line in lines))
            previous = len(terminal.data)
            terminal.read(0.25)
            assert len(terminal.data) == previous, "the confirmation prompt was redrawn"
            os.write(terminal.master, b"yes\n")
            waiting = terminal.wait_for(lambda lines: lines and lines[-1] == "S3 SDK  DeleteObject  s3://bucket/p/A")
            assert waiting[-2] == "progress: 0/1 [----------]"
            deleting.set()
            final = terminal.finish()
            assert any(line == 'remove "s3://bucket/p/A"' for line in final), final
            assert final[-1] == "progress: 1/1 [##########]", final
        finally:
            deleting.set()
            terminal.close()

        removed = faults.run(binary, endpoint, work, ["rm", "s3://bucket/p/B", "--auto-approve"], 0)
        assert removed.stdout == b'remove "s3://bucket/p/B"\n'
        assert all(value not in removed.stderr for value in (b"\x1b[", b"progress:", b"S3 SDK"))


def move(binary, work):
    keys = {"source": '"original"'}

    def route(request, state):
        key = urllib.parse.urlsplit(request["path"]).path.rsplit("/", 1)[-1]
        method = request["method"]
        if method == "HEAD":
            return faults.head(3, ETag=keys[key]) if key in keys else faults.response(404)
        if method == "PUT":
            assert key == "destination" and request["copy"]
            keys[key] = '"verified"'
            return faults.response(body=b'<CopyObjectResult><ETag>"verified"</ETag></CopyObjectResult>')
        assert method == "DELETE" and key == "source"
        state.part.set()
        assert state.release.wait(30)
        del keys[key]
        return faults.response(204)

    with faults.fixture(route) as (state, endpoint):
        terminal = Terminal(binary, endpoint, work, ["mv", "s3://bucket/source", "s3://bucket/destination"])
        try:
            assert state.part.wait(20)
            waiting = terminal.wait_for(lambda lines: lines and lines[-1] == "S3 SDK  DeleteObject  s3://bucket/source")
            assert waiting[-3].endswith(" deleting"), waiting
            assert waiting[-2] == "progress: 0/1 [----------] · copied 1/1", waiting
            state.release.set()
            final = terminal.finish()
            assert final[-2] == 'move "s3://bucket/source -> s3://bucket/destination" (3.00B 3bytes)', final
            assert final[-1] == "progress: 1/1 [##########] · copied 1/1", final
        finally:
            state.release.set()
            terminal.close()


def reconcile_and_restore(binary, work):
    def route(request, _state):
        url = urllib.parse.urlsplit(request["path"])
        if request["method"] == "HEAD":
            return faults.head(3, **{"x-amz-storage-class": "DEEP_ARCHIVE"})
        if request["method"] == "GET":
            assert "list-type=2" in url.query, request
            return faults.response(body=listing(["scope/cold"]), hang=True)
        assert request["method"] == "POST" and "restore" in url.query, request
        return faults.response(202, hang=True)

    cold = "s3://bucket/scope/cold space%+?.bin"
    cases = [
        (["reconcile", "s3://bucket/scope/", "-r"], "ListObjectsV2", "s3://bucket/scope/", "reconcile observed="),
        (["restore", "--restore-duration", "7d", cold], "RestoreObject", cold, "restore accepted "),
    ]
    for args, api, uri, receipt in cases:
        with faults.fixture(route) as (state, endpoint):
            terminal = Terminal(binary, endpoint, work, args)
            try:
                live = terminal.wait_for(lambda lines: lines and lines[-1] == f"S3 SDK  {api}  {uri}")
                assert sum(line.startswith("S3 SDK") for line in live) == 1, live
                state.release.set()
                final = terminal.finish()
                assert any(line.startswith(receipt) for line in final), final
                assert all(not line.startswith("S3 SDK") for line in final), final
            finally:
                state.release.set()
                terminal.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="private-archive-progress-") as directory:
        work = pathlib.Path(directory)
        run(args.binary.resolve(), work)
        move(args.binary.resolve(), work)
        reconcile_and_restore(args.binary.resolve(), work)
    print("terminal progress and realtime SDK log passed for cp, rm, mv, reconcile and restore")
