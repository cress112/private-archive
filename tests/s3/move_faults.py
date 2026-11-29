"""Check mv's conditional requests and partial outcomes on loopback."""
import argparse
import pathlib
import tempfile
import urllib.parse

import faults


def check_move(binary, work, failure):
    (work / "config").write_text("")
    keys = {"from/a": '"a"', "from/b": '"b"', "from/skip.tmp": '"skip"'}
    mutations = []

    def route(request, _state):
        method = request["method"]
        url = urllib.parse.urlsplit(request["path"])
        key = urllib.parse.unquote(url.path.removeprefix("/bucket/"))
        headers = request["headers"]
        if method == "GET":
            assert "list-type=2" in url.query
            rows = "".join(
                f"<Contents><Key>{key}</Key><Size>3</Size>"
                f"<ETag>{etag}</ETag><StorageClass>STANDARD</StorageClass></Contents>"
                for key, etag in keys.items() if key.startswith("from/")
            )
            return faults.response(body=f"<ListBucketResult><IsTruncated>false</IsTruncated>{rows}</ListBucketResult>".encode())
        if method == "HEAD":
            return faults.head(3, ETag=keys[key], **{"x-amz-storage-class": "STANDARD"}) if key in keys else faults.response(404)
        mutations.append((method, key))
        if method == "PUT":
            original = urllib.parse.unquote(headers["x-amz-copy-source"]).lstrip("/").removeprefix("bucket/")
            assert headers["x-amz-copy-source-if-match"] == keys[original]
            assert headers["if-none-match"] == "*"
            if key == "to/b" and failure == "copy-failure":
                return faults.error(500)
            if key == "to/b" and failure == "destination-race":
                keys[key] = '"external"'
                return faults.response(412, b"<Error><Code>PreconditionFailed</Code></Error>")
            keys[key] = f'"copy-{original[-1]}"'
            etag = '"different"' if key == "to/b" and failure == "verification" else keys[key]
            return faults.response(body=f"<CopyObjectResult><ETag>{etag}</ETag></CopyObjectResult>".encode())
        assert method == "DELETE" and headers["if-match"] == keys[key]
        if failure == "source-race":
            keys[key] = '"external"'
            return faults.response(412, b"<Error><Code>PreconditionFailed</Code></Error>")
        del keys[key]
        return faults.response(204)

    with faults.fixture(route) as (state, endpoint):
        result = faults.run(
            binary, endpoint, work,
            ["mv", "s3://bucket/from/", "s3://bucket/to/", "-r", "--ignore", "*.tmp"],
            int(failure is not None),
        )
        assert all("skip.tmp" not in request["path"] for request in state.seen)
        assert mutations[:2] == [("PUT", "to/a"), ("PUT", "to/b")]
        first_copy = next(i for i, request in enumerate(state.seen) if request["method"] == "PUT")
        destinations = {request["path"] for request in state.seen[:first_copy] if request["method"] == "HEAD"}
        assert {"/bucket/to/a", "/bucket/to/b"} <= destinations
        if failure is None:
            assert mutations[2:] == [("DELETE", "from/a"), ("DELETE", "from/b")]
            assert set(keys) == {"from/skip.tmp", "to/a", "to/b"}
        else:
            assert {"from/a", "from/b", "from/skip.tmp"} <= set(keys)
            if failure == "source-race":
                assert mutations[2:] == [("DELETE", "from/a")]
                assert keys["from/a"] == '"external"'
            else:
                assert len(mutations) == 2
            if failure == "destination-race":
                assert keys["to/b"] == '"external"'
            assert b"removed=0" in result.stderr


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    args = parser.parse_args()
    for failure in [None, "copy-failure", "destination-race", "verification", "source-race"]:
        with tempfile.TemporaryDirectory(prefix="archive-mv-fault-") as directory:
            check_move(args.binary.resolve(), pathlib.Path(directory), failure)
        print(f"{failure or 'success'}: passed")


if __name__ == "__main__":
    main()
