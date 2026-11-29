"""Native browser actions against a unique prefix in the Docker S3 fixture."""
import argparse
import json
import pathlib
import subprocess
import tempfile
import uuid
from unittest.mock import patch

from workflow import Runner, faults, idle, select, shot

ENDPOINT = "http://127.0.0.1:18333"
BUCKET = "s3://private-archive-test"


def action(event, **kwargs):
    return {"action": event, **kwargs}


def mark(column, uri, kind):
    return action("mark_uri", column=column, uri=uri, kind=kind)


def click(x, y=126, button="left"):
    return action("click", x=x, y=y, button=button)


def job(count, active=0, **kwargs):
    return action("wait_jobs", count=count, active=active, **kwargs)


def statuses(state):
    return {row["id"]: row for row in state["jobs"]}


def selection_flow(binary, cli, work, images, prefix):
    (work / "config").write_text("")
    item = work / "loose.txt"
    item.write_bytes(b"loose")
    folder = work / "localfolder"
    folder.mkdir()
    child_data = b"child" * 256
    (folder / "child.bin").write_bytes(child_data)
    downloads = work / "downloads"
    downloads.mkdir()

    def call(*args, expected=0):
        return faults.run(cli, ENDPOINT, work, args, expected)

    uri = BUCKET + "/" + prefix
    try:
        call("cp", str(item), uri + "loose.txt")
        call("cp", str(folder / "child.bin"), uri + "folder/nested/child.bin")
        call("cp", str(item), uri + "collision/nested/child.bin")
        error = call("mv", uri + "folder/", uri + "collision/", "--recursive", expected=1)
        assert b"Conflict" in error.stderr and (uri + "collision/nested/child.bin").encode() in error.stderr
        assert (uri + "folder/nested/child.bin").encode() in call("ls", uri + "folder/", "-r").stdout

        navigation = [select(0, BUCKET, "root"), select(1, uri)]
        actions = navigation + [
            click(54), click(145), click(244), shot("unchecked"),
            click(711, 228), mark(2, uri + "loose.txt", "object"),
            select(2, uri + "folder/"), action("wait_directory_size"), shot("recursive-size"),
            select(3, uri + "folder/nested/"),
            select(4, uri + "folder/nested/child.bin", "object"), shot("object-size"),
            mark(4, uri + "folder/nested/child.bin", "object"), shot("checked"),
            click(54), action("wait_picker"), shot("native-download-panel"),
            action("picker_cancel"), action("wait_picker_done"), shot("download-cancelled"),
            action("mock_picker_paths", paths=[str(downloads)]), click(54),
            job(1), shot("downloaded"),
            click(385), action("wait_picker"), shot("native-upload-panel"),
            action("picker_cancel"), action("wait_picker_done"), shot("upload-cancelled"),
            action("mock_picker_paths", paths=[str(item), str(folder)]), click(385),
            select(1, uri), shot("upload-destination"),
            action("selection_fields", folder="../escape"), action("selection_submit"),
            action("wait_form"), shot("invalid-upload-path"),
            action("selection_fields", folder="dir_a/dir_b"), action("selection_submit"),
            job(2), shot("uploaded"),
            click(560, 228, "right"), shot("row-context-menu"), click(620, 345),
            shot("rename-form"), action("selection_fields", name="renamed"),
            action("selection_submit"), job(3), shot("renamed"),
            action("reload"), idle(), select(1, uri), shot("reloaded-folder"),
            select(2, uri + "loose.txt", "object"), action("row_action", selected=True, kind=3),
            shot("rename-file-form"), action("selection_fields", name="loose-renamed.txt"),
            action("selection_submit"), job(4), shot("renamed-file"),
            action("reload"), idle(), select(1, uri), shot("reloaded"),
            mark(2, uri + "renamed/", "directory"), mark(2, uri + "loose-renamed.txt", "object"),
            click(145), job(5, active=1, confirm=1), shot("confirm"),
            action("job_reply", approved=False), job(5), shot("declined"),
            action("jobs_close"), click(145), job(6, active=1, confirm=1),
            action("job_reply", approved=True), job(6), shot("deleted"),
            action("jobs_close"), action("reload"), idle(), shot("deleted-reload"),
            action("jobs"), action("job_select", id="1"), shot("download-progress"),
            action("job_select", id="3"), shot("move-progress"), action("jobs_close"),
        ]
        runner = Runner(binary, work, images, ENDPOINT, timeout=130)
        # Slint's in-window menu uses the same MenuItems as the AppKit popup
        # and accepts the fixture's pointer events.
        with patch.dict("os.environ", {"SLINT_NO_MUDA": "1"}):
            states = runner.run("browser-actions", actions)
        assert not states["unchecked"]["marked_actions_enabled"] and not states["unchecked"]["jobs"]
        assert states["recursive-size"]["details"][2] == {"label": "配下の合計サイズ", "value": "1.28 kB (1280 bytes)"}
        assert states["object-size"]["details"][2] == {"label": "サイズ", "value": "1.28 kB (1280 bytes)"}
        assert states["checked"]["marked_actions_enabled"] and states["checked"]["marked_count"] == 3
        assert states["native-download-panel"]["picker_visible"]
        assert not states["download-cancelled"]["jobs"]
        assert (downloads / "folder/nested/child.bin").read_bytes() == child_data
        assert (downloads / "loose.txt").read_bytes() == b"loose"
        assert len(list(downloads.rglob("*.bin"))) == 1
        assert "コピー 2件" in statuses(states["downloaded"])["1"]["summary"]
        progress = states["download-progress"]["job_progress"]
        assert progress["label"] == "progress: 2/2" and progress["fraction"] == 1.0
        assert len(progress["rows"]) == 2 and all(row["label"].startswith("copy ") for row in progress["rows"])
        assert {row["status"] for row in progress["rows"]} == {"(1.28KB 1280bytes)", "(5.00B 5bytes)"}
        assert states["native-upload-panel"]["picker_visible"]
        assert not states["upload-cancelled"]["upload_active"]
        assert states["upload-destination"]["upload_active"]
        assert states["invalid-upload-path"]["upload_active"] and states["invalid-upload-path"]["form"]["error"]
        assert len(states["invalid-upload-path"]["jobs"]) == 1
        assert "コピー 2件" in statuses(states["uploaded"])["2"]["summary"]
        assert states["rename-form"]["action_name"] == "folder"
        assert "元を削除 1件" in statuses(states["renamed"])["3"]["summary"]
        assert states["move-progress"]["job_progress"]["label"] == "progress: 1/1 · コピー済み 1/1"
        assert states["rename-file-form"]["action_name"] == "loose.txt"
        assert "元を削除 1件" in statuses(states["renamed-file"])["4"]["summary"]
        assert "renamed" in [row["name"] for row in states["reloaded"]["columns"][2]["rows"]]
        confirm = statuses(states["confirm"])["5"]["confirmation"]
        assert uri + "renamed/" in confirm and uri + "loose-renamed.txt" in confirm and "2件 · 合計 1285 bytes" in confirm
        assert "拒否" in statuses(states["declined"])["5"]["title"]
        assert "削除 2件" in statuses(states["deleted"])["6"]["summary"]
        assert states["deleted"]["job_progress"]["label"] == "progress: 2/2"
        assert not states["deleted-reload"]["marked_actions_enabled"]
        contents = call("ls", uri, "-r").stdout.decode().splitlines()
        assert sorted(contents) == sorted(uri + suffix for suffix in [
            "collision/nested/child.bin", "dir_a/dir_b/loose.txt", "dir_a/dir_b/localfolder/child.bin",
        ])
        return runner.results
    finally:
        cleanup = subprocess.run(
            faults.command(cli, ENDPOINT, work, ["rm", uri, "-r", "--auto-approve"]),
            cwd=work, env=faults.environment(work), capture_output=True, timeout=55,
        )
        assert cleanup.returncode == 0 or (
            cleanup.returncode == 1 and b"no targets after selection and ignore" in cleanup.stderr
        ), cleanup.stderr.decode()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--cli", type=pathlib.Path, required=True)
    parser.add_argument("--report", type=pathlib.Path, required=True)
    parser.add_argument("--screenshots", type=pathlib.Path, required=True)
    args = parser.parse_args()
    args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="archive-browser-actions-") as directory:
        results = selection_flow(
            args.binary.resolve(), args.cli.resolve(), pathlib.Path(directory),
            args.screenshots, "gui-selection-" + uuid.uuid4().hex + "/",
        )
    report = {"cases": results, "passed": len(results), "real_aws_requests": 0, "test_prefix_cleaned": True}
    args.report.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps({k: v for k, v in report.items() if k != "cases"}))


if __name__ == "__main__":
    main()
