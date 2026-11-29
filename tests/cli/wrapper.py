"""Check profile handoff to the CLI wrapper and the macOS launcher offline."""

import json
import os
import pathlib
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
REMOVE = (
    "AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY SECRET_ACCESS_KEY AWS_SESSION_TOKEN "
    "AWS_SECURITY_TOKEN AWS_CREDENTIAL_EXPIRATION AWS_ACCOUNT_ID AWS_ROLE_ARN "
    "AWS_ROLE_SESSION_NAME AWS_WEB_IDENTITY_TOKEN_FILE AWS_CONTAINER_CREDENTIALS_RELATIVE_URI "
    "AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_AUTHORIZATION_TOKEN "
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE AWS_DEFAULT_PROFILE AWS_ENDPOINT_URL "
    "AWS_ENDPOINT_URL_S3 AWS_ENDPOINT_URL_STS"
).split()
OBSERVE = REMOVE + [
    "AWS_PROFILE", "AWS_REGION", "AWS_DEFAULT_REGION", "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE", "AWS_EC2_METADATA_DISABLED", "PRIVATE_ARCHIVE_AWS_PROFILE",
]


def run_suite(include_native=False):
    with tempfile.TemporaryDirectory(prefix="archive-wrapper-") as directory:
        work = pathlib.Path(directory)
        probe = work / "probe with spaces"
        probe.write_text(
            '#!/usr/bin/env python3\nimport json,os,sys\nkeys=' + repr(OBSERVE)
            + '\nprint(json.dumps({"args":sys.argv[1:],"env":{k:os.environ[k] '
              'for k in keys if k in os.environ}}))\nsys.exit(7)\n'
        )
        probe.chmod(0o700)
        fake_aws = work / "aws"
        fake_aws.write_text('#!/bin/sh\n: > "$ARCHIVE_AWS_CALLED"\nexit 9\n')
        fake_aws.chmod(0o700)
        called = work / "aws-called"
        marker = work / "must-not-execute"
        base = {
            key: value for key, value in os.environ.items()
            if not key.startswith(("AWS_", "PRIVATE_ARCHIVE_"))
        }
        base.update({key: "dummy-parent" for key in REMOVE})
        base.update(
            PATH=str(work) + os.pathsep + base["PATH"],
            AWS_CONFIG_FILE="shared-config",
            AWS_SHARED_CREDENTIALS_FILE="shared-credentials",
            ARCHIVE_AWS_CALLED=str(called),
        )
        args = ["--config", "space/設定.toml", "--index-location", "s3://bucket/literal$(noop)", "--ignore", "a,b\\,c"]
        kinds = ["cli", "native"] if include_native else ["cli"]
        if include_native:
            native = work / "app/Contents/MacOS"
            native.mkdir(parents=True)
            resources = native.parent / "Resources"
            resources.mkdir()
            shutil.copy2(ROOT / "scripts/private-archive-session.sh", resources)
            shutil.copy2(probe, native / "private-archive-gui")
            subprocess.run(
                ["xcrun", "clang", "-std=c11", "-Wall", "-Wextra", "-Werror",
                 ROOT / "scripts/macos/launcher.c", "-o", native / "launcher"],
                check=True,
            )

        count = 0
        wrapper = ROOT / "scripts/private-archive.sh"
        for kind in kinds:
            if kind == "native":
                command, env = [str(native / "launcher")], base
            else:
                command = ["/bin/bash", str(wrapper)]
                env = dict(base, PRIVATE_ARCHIVE_BIN=str(probe))
            literal = f"$(touch {marker})"
            for supplied, profile, region in (
                ({}, "private-archive", None),
                ({"AWS_PROFILE": "shell-profile"}, "shell-profile", None),
                ({"AWS_PROFILE": "shell-profile", "PRIVATE_ARCHIVE_AWS_PROFILE": literal,
                  "AWS_REGION": "", "AWS_DEFAULT_REGION": "us-west-2"}, literal, "us-west-2"),
                ({"AWS_REGION": "us-east-2", "AWS_DEFAULT_REGION": "us-west-2"}, "private-archive", "us-east-2"),
            ):
                result = subprocess.run([*command, *args], env=dict(env, **supplied), cwd="/",
                                        capture_output=True, text=True)
                assert result.returncode == 7, result.stderr
                expected = {
                    "AWS_PROFILE": profile, "AWS_CONFIG_FILE": "shared-config",
                    "AWS_SHARED_CREDENTIALS_FILE": "shared-credentials", "AWS_EC2_METADATA_DISABLED": "true",
                }
                if region:
                    expected.update(AWS_REGION=region, AWS_DEFAULT_REGION=region)
                assert json.loads(result.stdout) == {"args": args, "env": expected}, result.stdout
                count += 1

            if kind == "native":
                continue
            readonly = subprocess.run(
                ["/bin/bash", "-c", 'readonly AWS_ACCESS_KEY_ID AWS_PROFILE; /bin/bash "$1" --help >/dev/null; '
                 'result=$?; test "$AWS_ACCESS_KEY_ID" = dummy-parent && '
                 'test "$AWS_PROFILE" = shell-profile && exit "$result"', "probe", str(wrapper)],
                env=dict(env, AWS_PROFILE="shell-profile"), capture_output=True, text=True,
            )
            assert readonly.returncode == 7, readonly.stderr
            project = work / f"relocated {kind}"
            scripts = project / "scripts"
            scripts.mkdir(parents=True)
            binaries = project / "target/bin"
            binaries.mkdir(parents=True)
            shutil.copy2(wrapper, scripts)
            shutil.copy2(ROOT / "scripts/private-archive-session.sh", scripts)
            shutil.copy2(probe, binaries / "private-archive")
            child = env.copy()
            child.pop("PRIVATE_ARCHIVE_BIN")
            relocated = subprocess.run(
                ["/bin/bash", str(scripts / wrapper.name), "--help"], cwd="/", env=child,
                capture_output=True, text=True,
            )
            assert relocated.returncode == 7 and json.loads(relocated.stdout)["args"] == ["--help"]
            sourced = subprocess.run(
                ["/bin/bash", "-c", 'source "$1" >/dev/null 2>&1; result=$?; '
                 'test "$result" = 2 && printf still-here', "probe", str(wrapper)],
                env=env, capture_output=True, text=True,
            )
            assert sourced.returncode == 0 and sourced.stdout == "still-here"

        assert not called.exists() and not marker.exists()
    return {
        "profile_argv_cases": count, "profile_handoff": True, "ambient_credentials_removed": True,
        "no_aws_cli": True, "readonly_parent": True, "project_relative_binary": True, "real_aws_requests": 0,
    }


if __name__ == "__main__":
    print(json.dumps(run_suite()))
