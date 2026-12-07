#!/usr/bin/env python3
"""On-demand AWS CodeBuild CLI for Needletail (`nt-build`).

Triggers per-second billed Debian 12 (glibc 2.36) Rust/PQC builds on AWS
CodeBuild, streams live CloudWatch Logs, estimates build cost, and fetches
SHA-256 verified binary artifacts from Cloudflare R2 or S3.

No third-party Python packages required (stdlib + `aws` CLI).
Never prints, logs, or passes secrets on command lines.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Iterable, Sequence

DEFAULT_PROFILE = os.environ.get("AWS_PROFILE") or "default"
DEFAULT_REGION = os.environ.get("AWS_REGION") or os.environ.get("AWS_DEFAULT_REGION") or "us-east-1"
DEFAULT_ENV = os.environ.get("NEEDLETAIL_BUILD_ENV", "prod")
DEFAULT_WORKSPACE = Path(__file__).resolve().parents[2]
DEFAULT_BUILDSPEC = DEFAULT_WORKSPACE / "shared-infra" / "codebuild" / "needletail" / "buildspec.yml"

COMPUTE_TYPES = {
    "medium": ("BUILD_GENERAL1_MEDIUM", 0.005),    # 4 vCPU, 7 GB  ($0.005/min)
    "large": ("BUILD_GENERAL1_LARGE", 0.010),      # 8 vCPU, 16 GB ($0.010/min)
    "2xlarge": ("BUILD_GENERAL1_2XLARGE", 0.135),  # 72 vCPU, 144 GB ($0.135/min)
}

VALID_TARGETS = ("av-mesh", "av-contrib", "needletail", "daw-nexus", "all")

EXCLUDED_DIR_NAMES = frozenset({
    "target",
    "node_modules",
    ".git",
    ".cargo",
    "__pycache__",
    ".venv",
    "dist",
})


def stack_name(env_name: str) -> str:
    return f"{env_name}-needletail-codebuild"


def estimate_cost_usd(size: str, duration_seconds: float) -> float:
    _, per_min = COMPUTE_TYPES[size]
    return round(per_min * (max(duration_seconds, 0.0) / 60.0), 4)


def package_local_repos(
    workspace: Path,
    repos: Sequence[str],
    archive_path: Path,
) -> int:
    """Create a `.tar.gz` containing the requested repos, excluding build/vcs bloat."""
    file_count = 0
    with tarfile.open(archive_path, "w:gz") as tar:
        for repo in repos:
            repo_dir = workspace / repo
            if not repo_dir.is_dir():
                raise FileNotFoundError(f"local repository directory not found: {repo_dir}")
            for root, dirs, files in os.walk(repo_dir):
                dirs[:] = sorted(d for d in dirs if d not in EXCLUDED_DIR_NAMES)
                root_path = Path(root)
                for fname in sorted(files):
                    fpath = root_path / fname
                    if fpath.is_symlink():
                        continue
                    rel = fpath.relative_to(workspace)
                    tar.add(fpath, arcname=str(rel), recursive=False)
                    file_count += 1
    return file_count


def verify_sha256sums(artifact_dir: Path) -> dict[str, str]:
    """Fail-closed SHA-256 verification of every binary listed in `SHA256SUMS`."""
    sums_path = artifact_dir / "SHA256SUMS"
    if not sums_path.is_file():
        raise FileNotFoundError(f"missing SHA256SUMS in {artifact_dir}")

    verified: dict[str, str] = {}
    base_resolved = artifact_dir.resolve()
    for line_no, raw_line in enumerate(sums_path.read_text().splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(f"malformed SHA256SUMS line {line_no}: {raw_line!r}")
        expected_hex, rel_name = parts[0].lower(), parts[1].lstrip("*").strip()
        if len(expected_hex) != 64 or any(c not in "0123456789abcdef" for c in expected_hex):
            raise ValueError(f"invalid SHA-256 digest on line {line_no}")
        if rel_name in ("SHA256SUMS", "manifest.json"):
            continue
        candidate = (artifact_dir / rel_name).resolve()
        if candidate.parent != base_resolved:
            raise ValueError(f"refusing path outside artifact dir: {rel_name!r}")
        if not candidate.is_file():
            raise FileNotFoundError(f"missing artifact named in SHA256SUMS: {rel_name}")

        digest = hashlib.sha256()
        with candidate.open("rb") as fh:
            for chunk in iter(lambda: fh.read(1024 * 1024), b""):
                digest.update(chunk)
        actual_hex = digest.hexdigest()
        if actual_hex != expected_hex:
            raise ValueError(
                f"SHA-256 mismatch for {rel_name}: expected {expected_hex}, got {actual_hex}"
            )
        verified[rel_name] = actual_hex
        os.chmod(candidate, 0o755)

    if not verified:
        raise ValueError("SHA256SUMS listed zero verifiable binaries")
    return verified


def build_start_payload(
    *,
    project_name: str,
    buildspec_text: str,
    target: str,
    size: str,
    source_mode: str,
    git_org: str,
    git_ref: str,
    build_id: str,
    run_tests: bool,
    source_s3_uri: str | None = None,
    cargo_features: str | None = None,
) -> dict:
    """Build the JSON input payload for `aws codebuild start-build --cli-input-json`."""
    compute_type, _ = COMPUTE_TYPES[size]
    env_overrides = [
        {"name": "BUILD_TARGET", "value": target, "type": "PLAINTEXT"},
        {"name": "SOURCE_MODE", "value": source_mode, "type": "PLAINTEXT"},
        {"name": "GIT_ORG", "value": git_org, "type": "PLAINTEXT"},
        {"name": "GIT_REF", "value": git_ref, "type": "PLAINTEXT"},
        {"name": "BUILD_ID", "value": build_id, "type": "PLAINTEXT"},
        {"name": "RUN_TESTS", "value": "1" if run_tests else "0", "type": "PLAINTEXT"},
    ]
    if source_s3_uri:
        env_overrides.append(
            {"name": "SOURCE_S3_URI", "value": source_s3_uri, "type": "PLAINTEXT"}
        )
    if cargo_features:
        env_overrides.append(
            {"name": "CARGO_FEATURES", "value": cargo_features, "type": "PLAINTEXT"}
        )
    return {
        "projectName": project_name,
        "computeTypeOverride": compute_type,
        "buildspecOverride": buildspec_text,
        "environmentVariablesOverride": env_overrides,
    }


def _aws_base_cmd(region: str, profile: str | None = None) -> list[str]:
    cmd = ["aws"]
    if profile:
        cmd.extend(["--profile", profile])
    cmd.extend(["--region", region])
    return cmd


def _aws_json(
    args: Sequence[str],
    region: str,
    profile: str | None = None,
    env: dict[str, str] | None = None,
) -> dict:
    cmd = [*_aws_base_cmd(region, profile), *args, "--output", "json"]
    out = subprocess.check_output(cmd, text=True, env=env)
    return json.loads(out)


def _stack_outputs(env_name: str, region: str, profile: str | None = None) -> dict[str, str]:
    data = _aws_json(
        ["cloudformation", "describe-stacks", "--stack-name", stack_name(env_name)],
        region=region,
        profile=profile,
    )
    stacks = data.get("Stacks") or []
    if not stacks:
        raise RuntimeError(f"CloudFormation stack {stack_name(env_name)} not found")
    return {o["OutputKey"]: o["OutputValue"] for o in stacks[0].get("Outputs", [])}


def _git_short_sha(workspace: Path, repo: str) -> str:
    try:
        return subprocess.check_output(
            ["git", "-C", str(workspace / repo), "rev-parse", "--short=12", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "local"


def cmd_run(args: argparse.Namespace) -> int:
    outputs = _stack_outputs(args.env, args.region, args.profile)
    project_name = outputs["CodeBuildProjectName"]
    build_bucket = outputs["BuildBucketName"]

    buildspec_path = Path(args.buildspec)
    buildspec_text = buildspec_path.read_text()

    now_unix = int(time.time())
    primary_repo = "av-mesh" if args.target == "all" else args.target
    build_id = args.build_id or f"{_git_short_sha(Path(args.workspace), primary_repo)}-{now_unix}"

    source_mode = "git"
    source_s3_uri: str | None = None
    if args.local:
        source_mode = "s3_tarball"
        repos = ["av-mesh", "av-contrib", "needletail"] if args.target == "all" else [args.target]
        with tempfile.TemporaryDirectory(prefix="nt-build-") as tmp:
            tar_path = Path(tmp) / f"{build_id}.tar.gz"
            count = package_local_repos(Path(args.workspace), repos, tar_path)
            size_mb = tar_path.stat().st_size / (1024 * 1024)
            source_s3_uri = f"s3://{build_bucket}/sources/{build_id}.tar.gz"
            print(f"Uploading local source ({count} files, {size_mb:.1f} MiB) -> {source_s3_uri}")
            subprocess.check_call(
                [*_aws_base_cmd(args.region, args.profile), "s3", "cp", str(tar_path), source_s3_uri]
            )

    payload = build_start_payload(
        project_name=project_name,
        buildspec_text=buildspec_text,
        target=args.target,
        size=args.size,
        source_mode=source_mode,
        git_org=args.git_org,
        git_ref=args.ref,
        build_id=build_id,
        run_tests=not args.no_tests,
        source_s3_uri=source_s3_uri,
        cargo_features=args.features,
    )
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as tf:
        json.dump(payload, tf)
        tf_path = tf.name
    try:
        resp = _aws_json(
            ["codebuild", "start-build", "--cli-input-json", f"file://{tf_path}"],
            region=args.region,
            profile=args.profile,
        )
    finally:
        os.unlink(tf_path)

    cb_id = resp["build"]["id"]
    print(f"Started CodeBuild: {cb_id}")
    print(f"  target   : {args.target} ({source_mode})")
    print(f"  compute  : {COMPUTE_TYPES[args.size][0]}")
    print(f"  build_id : {build_id}")

    if not args.follow:
        return 0

    return _follow_build(cb_id, args.size, args.region, args.profile, build_id, args.target)


def _follow_build(
    cb_id: str,
    size: str,
    region: str,
    profile: str | None,
    build_id: str,
    target: str,
) -> int:
    start_t = time.monotonic()
    next_token: str | None = None
    log_group: str | None = None
    log_stream: str | None = None

    while True:
        info = _aws_json(
            ["codebuild", "batch-get-builds", "--ids", cb_id],
            region=region,
            profile=profile,
        )
        build = info["builds"][0]
        logs = build.get("logs") or {}
        if not log_group and logs.get("groupName") and logs.get("streamName"):
            log_group = logs["groupName"]
            log_stream = logs["streamName"]

        if log_group and log_stream:
            cmd = [
                "logs",
                "get-log-events",
                "--log-group-name",
                log_group,
                "--log-stream-name",
                log_stream,
                "--start-from-head",
            ]
            if next_token:
                cmd.extend(["--next-token", next_token])
            try:
                ev = _aws_json(cmd, region=region, profile=profile)
                for item in ev.get("events", []):
                    sys.stdout.write(item.get("message", ""))
                    if not item.get("message", "").endswith("\n"):
                        sys.stdout.write("\n")
                sys.stdout.flush()
                new_token = ev.get("nextForwardToken")
                if new_token:
                    next_token = new_token
            except subprocess.CalledProcessError:
                pass

        status = build["buildStatus"]
        if status != "IN_PROGRESS":
            elapsed = time.monotonic() - start_t
            cost = estimate_cost_usd(size, elapsed)
            print(f"\nBuild {status} in {elapsed:.1f}s (est. CodeBuild cost: ${cost:.4f})")
            if status == "SUCCEEDED":
                print(f"Fetch verified binaries with:")
                print(
                    f"  python3 needletail/scripts/nt-build.py fetch "
                    f"--repo {target if target != 'all' else 'av-mesh'} "
                    f"--build-id {build_id} --out ./dist/{build_id}"
                )
                return 0
            return 1
        time.sleep(3)


def cmd_fetch(args: argparse.Namespace) -> int:
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    prefix = f"builds/{args.repo}/{args.build_id}/linux-x86_64/"

    if args.from_s3:
        outputs = _stack_outputs(args.env, args.region, args.profile)
        src = f"s3://{outputs['BuildBucketName']}/{prefix}"
        subprocess.check_call(
            [*_aws_base_cmd(args.region, args.profile), "s3", "sync", src, str(out_dir)]
        )
    else:
        r2_endpoint = args.r2_endpoint or os.environ.get("R2_ENDPOINT")
        r2_bucket = args.r2_bucket or os.environ.get("R2_BUILDS_BUCKET", "needletail-builds")
        if not r2_endpoint:
            raise RuntimeError(
                "Set R2_ENDPOINT (or pass --r2-endpoint / --from-s3) to fetch artifacts"
            )
        src = f"s3://{r2_bucket}/{prefix}"
        env = os.environ.copy()
        if "R2_ACCESS_KEY_ID" in env:
            env["AWS_ACCESS_KEY_ID"] = env["R2_ACCESS_KEY_ID"]
        if "R2_SECRET_ACCESS_KEY" in env:
            env["AWS_SECRET_ACCESS_KEY"] = env["R2_SECRET_ACCESS_KEY"]
        subprocess.check_call(
            ["aws", "s3", "sync", src, str(out_dir), "--endpoint-url", r2_endpoint],
            env=env,
        )

    verified = verify_sha256sums(out_dir)
    print(f"Verified {len(verified)} artifact(s) in {out_dir}:")
    for name, digest in sorted(verified.items()):
        print(f"  {digest[:16]}...  {name}")
    return 0


def cmd_list(args: argparse.Namespace) -> int:
    outputs = _stack_outputs(args.env, args.region, args.profile)
    project_name = outputs["CodeBuildProjectName"]
    ids_resp = _aws_json(
        [
            "codebuild",
            "list-builds-for-project",
            "--project-name",
            project_name,
            "--sort-order",
            "DESCENDING",
        ],
        region=args.region,
        profile=args.profile,
    )
    ids = (ids_resp.get("ids") or [])[: args.limit]
    if not ids:
        print(f"No builds found for {project_name}")
        return 0
    details = _aws_json(
        ["codebuild", "batch-get-builds", "--ids", *ids],
        region=args.region,
        profile=args.profile,
    )
    for b in details.get("builds", []):
        print(
            f"{b['id']}  {b['buildStatus']:11s}  "
            f"{b.get('environment', {}).get('computeType', '?'):22s}  "
            f"{b.get('startTime', '')}"
        )
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="nt-build",
        description="Trigger and fetch Needletail on-demand AWS CodeBuild builds",
    )
    p.add_argument("--env", default=DEFAULT_ENV, help="CFN stack environment prefix (default: prod)")
    p.add_argument("--profile", default=DEFAULT_PROFILE, help="AWS CLI profile (default: default / yl.vin)")
    p.add_argument("--region", default=DEFAULT_REGION, help="AWS region (default: us-east-1)")
    sub = p.add_subparsers(dest="cmd", required=True)

    run = sub.add_parser("run", help="Start an on-demand linux-x86_64 CodeBuild run")
    run.add_argument("--target", choices=VALID_TARGETS, default="av-mesh")
    run.add_argument("--size", choices=tuple(COMPUTE_TYPES.keys()), default="large")
    run.add_argument("--git-org", default="wavey-ai")
    run.add_argument("--ref", default="main", help="Git branch, tag, or commit SHA")
    run.add_argument("--local", action="store_true", help="Upload local workspace tree instead of cloning git")
    run.add_argument("--workspace", default=str(DEFAULT_WORKSPACE))
    run.add_argument("--buildspec", default=str(DEFAULT_BUILDSPEC))
    run.add_argument("--build-id", default=None, help="Explicit artifact build ID")
    run.add_argument("--features", default=None, help="Optional extra cargo features")
    run.add_argument("--no-tests", action="store_true", help="Skip cargo test before release build")
    run.add_argument("--follow", action="store_true", help="Stream CloudWatch Logs until completion")
    run.set_defaults(func=cmd_run)

    fetch = sub.add_parser("fetch", help="Download and SHA-256 verify build artifacts")
    fetch.add_argument("--repo", required=True, help="Repository name (e.g. av-mesh)")
    fetch.add_argument("--build-id", required=True, help="Artifact build ID")
    fetch.add_argument("--out", required=True, help="Destination directory")
    fetch.add_argument("--r2-endpoint", default=None)
    fetch.add_argument("--r2-bucket", default=None)
    fetch.add_argument("--from-s3", action="store_true", help="Fetch from S3 fallback bucket instead of R2")
    fetch.set_defaults(func=cmd_fetch)

    ls = sub.add_parser("list", help="List recent CodeBuild runs")
    ls.add_argument("--limit", type=int, default=10)
    ls.set_defaults(func=cmd_list)
    return p


def main(argv: Iterable[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(list(argv) if argv is not None else None)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
