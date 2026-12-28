from __future__ import annotations

import re
import unittest
from pathlib import Path
from typing import Any

import yaml


DEPLOY_DIR = Path(__file__).parents[1]
WINDOWS_TASKS = DEPLOY_DIR / "tasks" / "native-windows.yml"
EXAMPLE_VARS = DEPLOY_DIR / "group_vars" / "all.example.yml"

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
FLOATING_URL_PATTERNS = (
    "-latest",
    "/latest",
    "win.rustup.rs",
    "aka.ms/vs/",
)

PINNED_BOOTSTRAP_VARS = (
    ("lan_mouse_windows_rustup_init_url", "lan_mouse_windows_rustup_init_sha256"),
    ("lan_mouse_windows_msys2_sfx_url", "lan_mouse_windows_msys2_sfx_sha256"),
    ("lan_mouse_windows_vs_buildtools_url", "lan_mouse_windows_vs_buildtools_sha256"),
)


def iter_tasks(tasks: list[dict[str, Any]]):
    for task in tasks:
        if not isinstance(task, dict):
            continue
        yield task
        for section in ("block", "rescue", "always"):
            nested = task.get(section)
            if isinstance(nested, list):
                yield from iter_tasks(nested)


def validate_win_get_url_task(task: dict[str, Any]) -> list[str]:
    errors: list[str] = []
    name = task.get("name", "<unnamed>")
    params = task.get("ansible.windows.win_get_url")
    if not isinstance(params, dict):
        return [f"Task {name!r}: ansible.windows.win_get_url must be a mapping"]

    url = str(params.get("url", ""))
    dest = str(params.get("dest", ""))
    checksum = str(params.get("checksum", "")).strip()
    algorithm = params.get("checksum_algorithm")
    force = params.get("force")

    if not checksum:
        errors.append(f"Task {name!r}: missing non-empty 'checksum'")
    if algorithm != "sha256":
        errors.append(
            f"Task {name!r}: 'checksum_algorithm' must be 'sha256', got {algorithm!r}"
        )
    if force is not True:
        errors.append(
            f"Task {name!r}: 'force' must be true to prevent reusing unverified cached files"
        )
    for pattern in FLOATING_URL_PATTERNS:
        if pattern in url:
            errors.append(f"Task {name!r}: url {url!r} uses floating pattern {pattern!r}")
    if "-latest" in dest:
        errors.append(f"Task {name!r}: dest {dest!r} references floating '-latest' filename")

    return errors


class WindowsBootstrapIntegrityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tasks = yaml.safe_load(WINDOWS_TASKS.read_text(encoding="utf-8"))
        cls.example_vars = yaml.safe_load(EXAMPLE_VARS.read_text(encoding="utf-8"))

    def test_all_win_get_url_tasks_enforce_sha256_and_avoid_floating_urls(self) -> None:
        win_get_url_tasks = [
            task
            for task in iter_tasks(self.tasks)
            if "ansible.windows.win_get_url" in task
        ]
        self.assertGreaterEqual(
            len(win_get_url_tasks),
            4,
            "Expected at least 3 bootstrap win_get_url tasks plus github_release",
        )

        violations: list[str] = []
        for task in win_get_url_tasks:
            violations.extend(validate_win_get_url_task(task))

        self.assertEqual(violations, [], "\n".join(violations))

    def test_example_vars_pin_immutable_https_urls_and_sha256_digests(self) -> None:
        for url_var, sha_var in PINNED_BOOTSTRAP_VARS:
            url = self.example_vars.get(url_var)
            sha = self.example_vars.get(sha_var)

            self.assertIsInstance(url, str, f"{url_var} must be defined as a string")
            self.assertTrue(
                url.startswith("https://"),
                f"{url_var} must use https://, got {url!r}",
            )
            for pattern in FLOATING_URL_PATTERNS:
                self.assertNotIn(
                    pattern,
                    url,
                    f"{url_var} must not use floating pattern {pattern!r}: {url!r}",
                )

            self.assertIsInstance(sha, str, f"{sha_var} must be defined as a string")
            self.assertRegex(
                sha,
                SHA256_RE,
                f"{sha_var} must be a 64-char lowercase hex SHA-256 digest, got {sha!r}",
            )

        signer = self.example_vars.get("lan_mouse_windows_vs_buildtools_signer_subject")
        self.assertIsInstance(signer, str)
        self.assertIn("CN=Microsoft Corporation", signer)

    def test_vs_buildtools_authenticode_check_precedes_execution(self) -> None:
        vs_block = next(
            (
                task
                for task in self.tasks
                if isinstance(task, dict)
                and task.get("name") == "Bootstrap Windows MSVC x64 Build Tools once"
            ),
            None,
        )
        self.assertIsNotNone(vs_block, "Missing VS Build Tools bootstrap block")
        block_tasks = vs_block.get("block", [])

        sig_index = None
        exec_index = None
        for idx, task in enumerate(block_tasks):
            shell = task.get("ansible.windows.win_shell", "")
            if isinstance(shell, str):
                if "Get-AuthenticodeSignature" in shell:
                    sig_index = idx
                    self.assertIn("Status -ne 'Valid'", shell)
                    self.assertIn("SignerCertificate.Subject", shell)
                    self.assertIn("lan_mouse_windows_vs_buildtools_signer_subject", shell)
                if "Start-Process" in shell and "vs_BuildTools.exe" in shell:
                    exec_index = idx

        self.assertIsNotNone(
            sig_index,
            "VS Build Tools bootstrap block must verify Authenticode signature",
        )
        self.assertIsNotNone(
            exec_index,
            "VS Build Tools bootstrap block must execute vs_BuildTools.exe",
        )
        self.assertLess(
            sig_index,
            exec_index,
            "Authenticode verification must run before executing vs_BuildTools.exe",
        )

    def test_policy_validator_rejects_unpinned_or_unverified_downloads(self) -> None:
        bad_task = {
            "name": "Bad floating download",
            "ansible.windows.win_get_url": {
                "url": "https://repo.msys2.org/distrib/msys2-x86_64-latest.sfx.exe",
                "dest": "{{ win_build_cache }}\\msys2-x86_64-latest.sfx.exe",
            },
        }
        errors = validate_win_get_url_task(bad_task)
        joined = "\n".join(errors)
        self.assertIn("missing non-empty 'checksum'", joined)
        self.assertIn("'checksum_algorithm' must be 'sha256'", joined)
        self.assertIn("'force' must be true", joined)
        self.assertIn("floating pattern '-latest'", joined)


if __name__ == "__main__":
    unittest.main()
