from __future__ import annotations

import re
import subprocess
import tempfile
import unittest
from pathlib import Path


PLAYBOOK = Path(__file__).parents[1] / "playbook.yml"


def extract_tls_cert_shell_script() -> str:
    content = PLAYBOOK.read_text(encoding="utf-8")
    marker = "- name: Generate persistent controller TLS certificate and key"
    start = content.index(marker)
    shell_marker = "ansible.builtin.shell: |"
    shell_start = content.index(shell_marker, start) + len(shell_marker)
    lines = content[shell_start:].splitlines()
    script_lines: list[str] = []
    base_indent: int | None = None
    for line in lines:
        if not line.strip():
            if base_indent is not None:
                script_lines.append("")
            continue
        indent = len(line) - len(line.lstrip(" "))
        if base_indent is None:
            base_indent = indent
        if indent < base_indent:
            break
        script_lines.append(line[base_indent:])
    return "\n".join(script_lines)


def render_and_run_cert_script(controller_host: str, controller_name: str = "controller") -> str:
    script = extract_tls_cert_shell_script()
    with tempfile.TemporaryDirectory() as tmpdir:
        tmp = Path(tmpdir)
        cert_file = tmp / "cert.pem"
        key_file = tmp / "key.pem"
        rendered = (
            script.replace(
                "{{ hostvars[displaymux_host_assignments['controller']].ansible_host }}",
                controller_host,
            )
            .replace("{{ displaymux_host_assignments['controller'] }}", controller_name)
            .replace("{{ tv_multiview_tls_cert_file }}", str(cert_file))
            .replace("{{ tv_multiview_tls_key_file }}", str(key_file))
        )
        subprocess.run(["/bin/sh", "-c", rendered], check=True, capture_output=True, text=True)
        inspect = subprocess.run(
            ["openssl", "x509", "-in", str(cert_file), "-noout", "-ext", "subjectAltName"],
            check=True,
            capture_output=True,
            text=True,
        )
        return inspect.stdout


class TlsSanGenerationTests(unittest.TestCase):
    def test_ipv6_hex_address_emits_ip_san(self) -> None:
        san = render_and_run_cert_script("2001:db8::abcd", "ctrl-v6")
        self.assertRegex(san, r"IP Address:2001:DB8:0:0:0:0:0:ABCD")
        self.assertIn("DNS:ctrl-v6", san)
        self.assertNotIn("DNS:2001:db8::abcd", san)

    def test_ipv6_uppercase_hex_and_brackets_emit_ip_san(self) -> None:
        san = render_and_run_cert_script("[FD00::CAFE:1]", "ctrl-v6-bracket")
        self.assertRegex(san, r"IP Address:FD00:0:0:0:0:0:CAFE:1")
        self.assertIn("DNS:ctrl-v6-bracket", san)
        self.assertNotIn("DNS:[FD00::CAFE:1]", san)
        self.assertNotIn("DNS:FD00::CAFE:1", san)

    def test_ipv6_loopback_emits_ip_san(self) -> None:
        san = render_and_run_cert_script("::1", "ctrl-local")
        self.assertRegex(san, r"IP Address:0:0:0:0:0:0:0:1")
        self.assertIn("DNS:ctrl-local", san)

    def test_ipv4_address_emits_ip_san(self) -> None:
        san = render_and_run_cert_script("192.168.1.50", "ctrl-v4")
        self.assertIn("IP Address:192.168.1.50", san)
        self.assertIn("DNS:ctrl-v4", san)

    def test_hostname_and_hex_only_hostname_emit_dns_san(self) -> None:
        san_host = render_and_run_cert_script("controller.lan", "ctrl-dns")
        self.assertIn("DNS:controller.lan", san_host)
        self.assertIn("DNS:ctrl-dns", san_host)
        self.assertNotIn("IP Address:", san_host)

        san_hex = render_and_run_cert_script("dead.beef", "ctrl-hex")
        self.assertIn("DNS:dead.beef", san_hex)
        self.assertIn("DNS:ctrl-hex", san_hex)
        self.assertNotIn("IP Address:", san_hex)


if __name__ == "__main__":
    unittest.main()
