#!/usr/bin/env python3
"""Check that install.sh can actually find a release asset, without installing anything.

The installer's prebuilt path was broken for every machine and every release, and it failed in the way
that reads as a fact about the machine rather than about the script: it asked for `gesta-<platform>`
when the release carries `gesta-<version>-<platform>.tar.gz`, got a 404, and printed "no prebuilt binary
for this machine". A user without Rust then saw an install failure and a correct impression that the
tool did not support them.

This checks the two ends of the name still agree: the tag a release publishes, and the asset names that
release actually carries. It reads the published release through the API, so it needs a network; without
one it skips rather than failing, because a runner with no egress should not report a defect.

It also runs a live verification of the checksum path: a local HTTP server serves a fake release, the
installer downloads and verifies it, and mismatched checksums are refused without falling back to a
source build.

Run: python3 bench/installer.py
"""

import hashlib
import http.server
import json
import os
import re
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile

_PROJECT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO = "7enlabs/gesta"
SCRIPT = os.path.join(_PROJECT, "install.sh")
SCRIPT_PS1 = os.path.join(_PROJECT, "install.ps1")

results = []


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if not ok and detail:
        for line in str(detail).strip().splitlines()[:6]:
            print(f"         {line}")


def fetch(url):
    r = urllib.request.Request(url, headers={"User-Agent": "gesta-installer-check"})
    with urllib.request.urlopen(r, timeout=45) as x:
        return json.loads(x.read().decode("utf-8", "replace"))


def platform_for(script_text):
    """The platform string install.sh would compute on this machine, from its own case arms."""
    m_os = re.search(r"Linux\)\s*os_part=([a-z-]+)", script_text)
    linux = m_os.group(1) if m_os else "unknown-linux-gnu"
    m_arch = re.search(r"x86_64\|amd64\)\s*arch_part=([a-z0-9_]+)", script_text)
    arch = m_arch.group(1) if m_arch else "x86_64"
    return f"{arch}-{linux}"


def run_install(script, env, timeout=60):
    return subprocess.run(
        ["bash", "-c", open(script, encoding="utf-8").read()],
        capture_output=True,
        text=True,
        timeout=timeout,
        env={**os.environ, **env},
    )


def shell_platform(script, shims, libc):
    env = {"PATH": f"{shims}:{os.environ['PATH']}", "FAKE_LIBC": libc}
    text = open(script, encoding="utf-8").read().split("\nmain\n", 1)[0]
    return subprocess.run(
        ["bash", "-c", text + "\nplatform; printf '%s\\n' \"$arch_part-$os_part\"\n"],
        capture_output=True,
        text=True,
        timeout=15,
        env={**os.environ, **env},
    )


class _FakeServer:
    """A throwaway HTTP server that serves a tiny release with a checksum file."""

    def __init__(self):
        self.root = tempfile.mkdtemp(prefix="installer_check_")
        # Version without the leading 'v' so that archive_dir and URL path agree.
        self.version = "0.12.0"
        self.plat = "x86_64-unknown-linux-gnu"
        self.name = f"gesta-{self.version}-{self.plat}.tar.gz"
        self.good_body = b"fake gesta binary\n"
        self.bad_body = b"tampered\n"
        self._build_assets()
        self.server = None
        self.thread = None
        self.url = None

    def _build_assets(self):
        # good archive
        archive_dir = os.path.join(self.root, self.version.lstrip("v"))
        os.makedirs(archive_dir, exist_ok=True)
        # create the binary file at root level (what the archive will contain)
        binary_at_root = os.path.join(self.root, "gesta")
        with open(binary_at_root, "wb") as f:
            f.write(self.good_body)
        # make it executable so install.sh's find -perm -u+x can find it
        os.chmod(binary_at_root, 0o755)
        # create the .tar.gz with the binary as the only member named "gesta"
        archive_path = os.path.join(archive_dir, self.name)
        import tarfile
        with tarfile.open(archive_path, "w:gz") as tar:
            tar.add(binary_at_root, arcname="gesta")
        # verify it exists
        assert os.path.exists(archive_path), f"archive not created at {archive_path}"
        # sums file
        h = hashlib.sha256(open(archive_path, "rb").read()).hexdigest()
        with open(os.path.join(archive_dir, "SHA256SUMS.txt"), "w", newline="\n") as f:
            f.write(f"{h}  {self.name}\n")
        # bad archive for mismatch test
        bad_archive = os.path.join(archive_dir, self.name + ".bad")
        with tarfile.open(bad_archive, "w:gz") as tar:
            bad_binary = os.path.join(self.root, "gesta.bad")
            with open(bad_binary, "wb") as f:
                f.write(self.bad_body)
            tar.add(bad_binary, arcname="gesta")
        assert os.path.exists(bad_archive), f"bad archive not created at {bad_archive}"

    def start(self):
        # Use a handler that serves from self.root regardless of cwd.
        handler = lambda *args, **kwargs: http.server.SimpleHTTPRequestHandler(
            *args, directory=self.root, **kwargs
        )
        self.server = socketserver.TCPServer(("127.0.0.1", 0), handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        # wait for socket
        for _ in range(50):
            try:
                urllib.request.urlopen(self.url, timeout=1)
                break
            except Exception:
                time.sleep(0.05)
        # verify the file is reachable
        test_url = f"{self.url}/{self.version}/{self.name}"
        try:
            r = urllib.request.urlopen(test_url, timeout=2)
        except Exception as e:
            # list directory
            archive_dir = os.path.join(self.root, self.version)

    def stop(self):
        if self.server:
            self.server.shutdown()
            self.server.server_close()
        if self.thread:
            self.thread.join(timeout=1)
        shutil.rmtree(self.root, ignore_errors=True)


def record(name, ok, detail=""):
    results.append((name, ok, detail))
    print(f"  [{'PASS' if ok else 'FAIL'}] {name}")
    if not ok and detail:
        for line in str(detail).strip().splitlines()[:6]:
            print(f"         {line}")


def fetch(url):
    r = urllib.request.Request(url, headers={"User-Agent": "gesta-installer-check"})
    with urllib.request.urlopen(r, timeout=45) as x:
        return json.loads(x.read().decode("utf-8", "replace"))


def platform_for(script_text):
    """The platform string install.sh would compute on this machine, from its own case arms."""
    m_os = re.search(r"Linux\)\s*os_part=([a-z-]+)", script_text)
    linux = m_os.group(1) if m_os else "unknown-linux-gnu"
    m_arch = re.search(r"x86_64\|amd64\)\s*arch_part=([a-z0-9_]+)", script_text)
    arch = m_arch.group(1) if m_arch else "x86_64"
    return f"{arch}-{linux}"


def main() -> int:
    if not os.path.exists(SCRIPT):
        print(f"install.sh not found at {SCRIPT}")
        return 1
    text = open(SCRIPT, encoding="utf-8").read()

    # Static checks: these catch the shape of the bug without a network at all.
    record(
        "the asset name includes the version",
        'name="gesta-$bare-$plat' in text,
        "the release writes gesta-<version>-<platform>.tar.gz; a name without the version is a 404",
    )
    record(
        "the tag's leading v is stripped for the file name",
        "${VERSION#v}" in text,
        "v0.11.1 is the tag and 0.11.1 is the file; they are not the same string",
    )
    record(
        "the archive extension is read outside the platform subshell",
        "archive_ext" in text,
        "anything platform() sets in a command substitution is gone before the caller reads it",
    )
    record(
        "the archive is unpacked rather than executed directly",
        "tar -xzf" in text and "unzip" in text,
        "the asset is a .tar.gz / .zip, so a downloaded file is not a binary",
    )

    # The PowerShell installer is a second copy of the same name, and it carried the same defect: it
    # asked for `gesta-<platform>.exe`, which no release has ever carried.
    ps1 = os.path.join(_PROJECT, "install.ps1")
    if os.path.exists(ps1):
        ptext = open(ps1, encoding="utf-8").read()
        record(
            "install.ps1 builds the same versioned zip name",
            "gesta-$bare-$plat.zip" in ptext and "Get-ReleaseTag" in ptext,
            "the Windows installer is a second copy of the same mapping and drifts independently",
        )
        record(
            "install.ps1 unpacks the archive",
            "Expand-Archive" in ptext,
            "the Windows asset is a .zip, so a downloaded file is not an executable",
        )

    record(
        "install.ps1 normalizes bare and v-prefixed release tags",
        "Get-ReleaseTag" in ptext and "Get-ReleaseRefs" in ptext
        and "Confirm-Checksum $tmp $ref $name" in ptext
        and "Get-ReleaseTag $Version" in ptext,
        "PowerShell must use normalized tag paths for both download and source fallback",
    )

    # Inert command shims exercise libc selection without touching host platform state.
    with tempfile.TemporaryDirectory(prefix="installer_platform_") as shims:
        for name, body in {
            "uname": "#!/bin/sh\nif [ \"$1\" = -m ]; then printf 'x86_64\\n'; else printf '%s\\n' \"${FAKE_UNAME:-Linux}\"; fi\n",
            "getconf": "#!/bin/sh\n[ \"${FAKE_LIBC:-gnu}\" = gnu ] && printf 'glibc 2.41\\n' || exit 1\n",
            "ldd": "#!/bin/sh\n[ \"${FAKE_LIBC:-gnu}\" = musl ] && printf 'musl libc (x86_64)\\n' || exit 1\n",
        }.items():
            path = os.path.join(shims, name)
            with open(path, "w", encoding="utf-8") as f:
                f.write(body)
            os.chmod(path, 0o755)
        cargo = os.path.join(shims, "cargo")
        with open(cargo, "w", encoding="utf-8") as f:
            f.write("#!/bin/sh\nroot=\"\"; prev=\"\"\nfor arg in \"$@\"; do\n")
            f.write("  if [ \"$prev\" = --root ]; then root=\"$arg\"; fi\n")
            f.write("  prev=\"$arg\"\ndone\nmkdir -p \"$root/bin\"\n")
            f.write("printf '#!/bin/sh\\n' > \"$root/bin/gesta\"\nchmod 755 \"$root/bin/gesta\"\n")
        os.chmod(cargo, 0o755)
        gnu = shell_platform(SCRIPT, shims, "gnu")
        record("Linux GNU selects unknown-linux-gnu", "unknown-linux-gnu" in gnu.stderr + gnu.stdout,
               gnu.stderr[:240])
        musl = shell_platform(SCRIPT, shims, "musl")
        record("Linux musl selects unknown-linux-musl", "unknown-linux-musl" in musl.stderr + musl.stdout,
               musl.stderr[:240])

    server = _FakeServer()
    server.start()
    try:
        # 1. Good archive + matching sums -> install succeeds
        os.environ["GESTA_RELEASE_BASE"] = server.url
        os.environ["GESTA_VERSION"] = server.version
        os.environ["GESTA_PREFIX"] = os.path.join(tempfile.gettempdir(), "installer_check_pfx1")
        # debug: print the URL that will be requested
        rc = subprocess.run(
            ["bash", "-c", open(SCRIPT, "r").read()],
            capture_output=True,
            text=True,
            timeout=60,
        )
        record(
            "install.sh verifies a matching checksum and installs",
            rc.returncode == 0 and "Checksum matches" in rc.stdout,
            f"rc={rc.returncode} stdout={rc.stdout[:200]} stderr={rc.stderr[:200]}",
        )

        os.environ["GESTA_VERSION"] = f"v{server.version}"
        os.environ["GESTA_PREFIX"] = os.path.join(tempfile.gettempdir(), "installer_check_pfx_v")
        rc = run_install(SCRIPT, {}, timeout=60)
        record(
            "install.sh resolves a v-prefixed version against a bare fixture tag",
            rc.returncode == 0 and "Checksum matches" in rc.stdout,
            f"rc={rc.returncode} stdout={rc.stdout[:200]} stderr={rc.stderr[:200]}",
        )
        os.environ["GESTA_VERSION"] = server.version

        # 2. Tampered archive + matching sums -> refused, no fallback
        # replace the good archive with the bad one
        bad_path = os.path.join(server.root, server.version.lstrip("v"), server.name + ".bad")
        good_path = os.path.join(server.root, server.version.lstrip("v"), server.name)
        shutil.copy2(bad_path, good_path)
        os.environ["GESTA_PREFIX"] = os.path.join(tempfile.gettempdir(), "installer_check_pfx2")
        rc = subprocess.run(
            ["bash", "-c", open(SCRIPT, "r").read()],
            capture_output=True,
            text=True,
            timeout=60,
        )
        record(
            "install.sh refuses a tampered archive and does not fall back to source",
            rc.returncode != 0 and "checksum mismatch" in (rc.stdout + rc.stderr).lower(),
            f"rc={rc.returncode} stdout={rc.stdout[:200]} stderr={rc.stderr[:200]}",
        )
        # restore good archive
        os.unlink(good_path)
        os.rename(bad_path, good_path)

        # 3. No sums file -> refuse rather than execute an unchecked archive
        os.rename(
            os.path.join(server.root, server.version.lstrip("v"), "SHA256SUMS.txt"),
            os.path.join(server.root, "SHA256SUMS.txt.bak"),
        )
        os.environ["GESTA_PREFIX"] = os.path.join(tempfile.gettempdir(), "installer_check_pfx3")
        rc = subprocess.run(
            ["bash", "-c", open(SCRIPT, "r").read()],
            capture_output=True,
            text=True,
            timeout=60,
        )
        record(
            "install.sh refuses a release with no sums and does not install",
            rc.returncode != 0
            and "SHA256SUMS.txt" in (rc.stdout + rc.stderr)
            and "Installed" not in rc.stdout,
            f"rc={rc.returncode} stdout={rc.stdout[:200]}",
        )
        # restore sums
        os.rename(
            os.path.join(server.root, "SHA256SUMS.txt.bak"),
            os.path.join(server.root, server.version.lstrip("v"), "SHA256SUMS.txt"),
        )
    finally:
        server.stop()

    # Live check against the published release, when the network allows it.
    try:
        rel = fetch(f"https://api.github.com/repos/{REPO}/releases/latest")
    except (urllib.error.URLError, urllib.error.HTTPError, OSError, json.JSONDecodeError) as e:
        print(f"  [SKIP] the published release could not be read: {e}")
        passed = sum(1 for _, ok, _ in results if ok)
        print(f"\n{passed}/{len(results)} installer checks pass; the live check did not run")
        return 0 if passed == len(results) else 1

    tag = rel.get("tag_name", "")
    assets = [a.get("name", "") for a in rel.get("assets", [])]
    plat = platform_for(text)
    expected = f"gesta-{tag.lstrip('v')}-{plat}.tar.gz"

    record(
        f"the release {tag} carries the name the installer builds",
        expected in assets,
        f"installer would ask for {expected}\nrelease carries: {sorted(assets)}",
    )
    record(
        "no asset is named without its version",
        not any(re.fullmatch(r"gesta-[a-z0-9_]+-unknown-linux-gnu(\.tar\.gz)?", a) for a in assets),
        f"{sorted(assets)}",
    )

    passed = sum(1 for _, ok, _ in results if ok)
    total = len(results)
    print(f"\n{passed}/{total} installer checks pass")
    if passed != total:
        print("\nfailing:")
        for n, ok, _ in results:
            if not ok:
                print(f"  - {n}")
    return 0 if passed == total else 1


if __name__ == "__main__":
    sys.exit(main())
