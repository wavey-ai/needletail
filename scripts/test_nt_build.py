import hashlib
import importlib.util
import stat
import tarfile
import tempfile
import unittest
from pathlib import Path

_SCRIPT = Path(__file__).resolve().parent / "nt-build.py"
_SPEC = importlib.util.spec_from_file_location("nt_build", _SCRIPT)
nt_build = importlib.util.module_from_spec(_SPEC)
assert _SPEC and _SPEC.loader
_SPEC.loader.exec_module(nt_build)


class NtBuildTest(unittest.TestCase):
    def test_package_local_repos_excludes_build_and_vcs_dirs(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp)
            (ws / "av-mesh" / "src").mkdir(parents=True)
            (ws / "av-mesh" / "target" / "release").mkdir(parents=True)
            (ws / "av-mesh" / ".git").mkdir(parents=True)
            (ws / "av-mesh" / "Cargo.toml").write_text("[package]\nname='av-mesh'\n")
            (ws / "av-mesh" / "src" / "main.rs").write_text("fn main() {}\n")
            (ws / "av-mesh" / "target" / "release" / "av-mesh").write_bytes(b"huge")
            (ws / "av-mesh" / ".git" / "HEAD").write_text("ref: refs/heads/main\n")

            archive = ws / "out.tar.gz"
            count = nt_build.package_local_repos(ws, ["av-mesh"], archive)
            self.assertEqual(count, 2)
            with tarfile.open(archive, "r:gz") as tar:
                names = sorted(tar.getnames())
            self.assertEqual(names, ["av-mesh/Cargo.toml", "av-mesh/src/main.rs"])

    def test_verify_sha256sums_accepts_valid_and_rejects_tamper_or_traversal(self):
        with tempfile.TemporaryDirectory() as tmp:
            art = Path(tmp)
            bin_bytes = b"\x7fELFfake-needletail-binary"
            (art / "av-mesh").write_bytes(bin_bytes)
            digest = hashlib.sha256(bin_bytes).hexdigest()
            (art / "SHA256SUMS").write_text(f"{digest}  av-mesh\n")

            verified = nt_build.verify_sha256sums(art)
            self.assertEqual(verified, {"av-mesh": digest})
            self.assertEqual(stat.S_IMODE((art / "av-mesh").stat().st_mode), 0o755)

            # Tamper 1 byte -> must fail closed
            (art / "av-mesh").write_bytes(b"\x7fELFtampered-binary")
            with self.assertRaises(ValueError):
                nt_build.verify_sha256sums(art)

            # Path traversal entry -> must fail closed
            (art / "SHA256SUMS").write_text(f"{digest}  ../escape\n")
            with self.assertRaises(ValueError):
                nt_build.verify_sha256sums(art)

    def test_build_start_payload_and_cost_estimation(self):
        payload = nt_build.build_start_payload(
            project_name="prod-needletail-build-x86_64",
            buildspec_text="version: 0.2\n",
            target="all",
            size="2xlarge",
            source_mode="s3_tarball",
            git_org="wavey-ai",
            git_ref="main",
            build_id="abc123-1700000000",
            run_tests=False,
            source_s3_uri="s3://bucket/sources/abc123.tar.gz",
            cargo_features="h3-tokio-quiche",
        )
        self.assertEqual(payload["computeTypeOverride"], "BUILD_GENERAL1_2XLARGE")
        env_map = {e["name"]: e["value"] for e in payload["environmentVariablesOverride"]}
        self.assertEqual(env_map["BUILD_TARGET"], "all")
        self.assertEqual(env_map["RUN_TESTS"], "0")
        self.assertEqual(env_map["SOURCE_S3_URI"], "s3://bucket/sources/abc123.tar.gz")
        self.assertEqual(env_map["CARGO_FEATURES"], "h3-tokio-quiche")
        self.assertAlmostEqual(nt_build.estimate_cost_usd("large", 180), 0.03)
        self.assertAlmostEqual(nt_build.estimate_cost_usd("2xlarge", 60), 0.135)


if __name__ == "__main__":
    unittest.main()
