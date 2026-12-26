#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Build an installable RenkuOS `.hpkg` bundle (`rsl-<version>-1-x86_64.hpkg`).

Stages cross-compiled host binaries (`rsld`, `rsl`, `rsl-gui`, `rsl-tray`),
guest assets (`rsl-agent`, `rsl-bootstrap.cpio.gz`, slim `vmlinux-7.3.9`), and the
user-session `launch_daemon` job (`data/user_launch/rsl`), then invokes the `package create` tool.
`vmm-cli` is provided by the `renku_virtualization` package dependency.
"""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

VMM_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_RENKU_SYSROOT = Path(
    os.environ.get("RENKU_SYSROOT")
    or os.environ.get("HAIKU_NVMM")
    or str(VMM_ROOT.parent / "haiku-nvmm")
)

PACKAGE_INFO_TEMPLATE = """\
name\t\t\trsl
version\t\t\t{version}-1
architecture\t\tx86_64
summary\t\t\t"Renku Subsystem for Linux (RSL) — NVMM VMM & WSL2/WSLg Linux subsystem"
description\t\t"Run multi-core Linux shells, servers, and native Wayland GUI apps (including Chrome) on RenkuOS via NVMM with thin QCOW2 disks, zero-copy IVSHMEM framebuffers, audio/clipboard sync, and Deskbar integration."
packager\t\t"RenkuOS Contributors <dev@renkuos.org>"
vendor\t\t\t"RenkuOS"
licenses {{
\t"MIT"
}}
copyrights {{
\t"2026 RenkuOS Contributors"
}}
urls {{
\t"https://renkuos.org"
}}
provides {{
\trsl = {version}
\tcmd:rsl = {version}
\tcmd:rsld = {version}
\tcmd:rsl_gui = {version}
}}
requires {{
\thaiku >= r1~beta5
\trenku_virtualization
\tcmd:curl
}}
"""


def find_package_tool(renku_sysroot: Path) -> Path:
    native = shutil.which("package")
    if native:
        return Path(native)
    cross = (
        renku_sysroot
        / "generated.x86_64/objects/linux/x86_64/release/tools/package/package"
    )
    if cross.is_file():
        return cross
    sys.exit(
        f"ERROR: `package` tool not found in PATH or '{cross}'. "
        "Set RENKU_SYSROOT (or HAIKU_NVMM) or run on RenkuOS."
    )


def find_xres_tool(renku_sysroot: Path) -> Path | None:
    native = shutil.which("xres")
    if native:
        return Path(native)
    cross = renku_sysroot / "generated.x86_64/objects/linux/x86_64/release/tools/xres"
    return cross if cross.is_file() else None


def verify_haiku_resources(bin_path: Path, expected_sig: bytes) -> None:
    data = bin_path.read_bytes()
    missing = []
    if b"BEOS:APP_SIG" not in data or expected_sig not in data:
        missing.append(f"BEOS:APP_SIG ({expected_sig.decode()})")
    if b"BEOS:ICON" not in data or b"ncif" not in data:
        missing.append("BEOS:ICON (HVIF)")
    if missing:
        sys.exit(
            f"ERROR: '{bin_path}' is missing required RenkuOS resources: {', '.join(missing)}. "
            "Ensure rc/xres ran during build."
        )


def copy_exec(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)
    dst.chmod(0o755)


def default_version() -> str:
    try:
        tag = subprocess.check_output(
            ["git", "describe", "--tags", "--abbrev=0", "--match", "v*.*.*"],
            cwd=VMM_ROOT,
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
        if tag.startswith("v"):
            return tag[1:]
    except Exception:
        pass
    return "0.1.0"


def main() -> None:
    ap = argparse.ArgumentParser(description="Build rsl-*.hpkg for RenkuOS")
    ap.add_argument(
        "--version",
        default=default_version(),
        help="Package version (default: latest vX.Y.Z git tag, or 0.1.0)",
    )
    ap.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Output .hpkg path (default: target/rsl-<version>-1-x86_64.hpkg)",
    )
    ap.add_argument(
        "--no-kernel",
        action="store_true",
        help="Omit kernels/vmlinux-7.3.9 / vmlinux-6.6.14 (smaller package if kernel is provided separately)",
    )
    ap.add_argument(
        "--no-bootstrap",
        action="store_true",
        help="Omit target/rsl-bootstrap.cpio.gz (breaks first-run auto-provisioning if omitted)",
    )
    args = ap.parse_args()

    out_hpkg = args.output or (VMM_ROOT / "target" / f"rsl-{args.version}-1-x86_64.hpkg")
    out_hpkg.parent.mkdir(parents=True, exist_ok=True)
    pkg_tool = find_package_tool(DEFAULT_RENKU_SYSROOT)

    renku_rel = VMM_ROOT / "target/x86_64-unknown-haiku/release"
    musl_rel = VMM_ROOT / "target/x86_64-unknown-linux-musl/release"

    tray_bin = renku_rel / "rsl-tray"
    if not tray_bin.is_file():
        candidates = sorted(
            (p for p in (VMM_ROOT / "target").rglob("rsl-tray") if p.is_file()),
            key=lambda p: p.stat().st_mtime,
            reverse=True,
        )
        if candidates:
            tray_bin = candidates[0]

    required_bins = {
        "bin/rsld": renku_rel / "rsld",
        "bin/rsl": renku_rel / "rsl",
        "bin/rsl-gui": renku_rel / "rsl-gui",
        "data/rsl/rsl-tray": tray_bin,
        "data/rsl/rsl-agent": musl_rel / "rsl-agent",
        "add-ons/RenkuShell/ControlCenter/rsl-cc-vm": renku_rel / "rsl-cc-vm",
        "add-ons/RenkuShell/ControlCenter/rsl-cc-shell": renku_rel / "rsl-cc-shell",
        "add-ons/RenkuShell/ControlCenter/rsl-cc-resources": renku_rel / "rsl-cc-resources",
        "add-ons/RenkuShell/Notifications/rsl-notify-customizer": renku_rel
        / "rsl-notify-customizer",
    }
    for rel_dst, src in required_bins.items():
        if not src.is_file():
            sys.exit(f"ERROR: missing required binary '{src}' for '{rel_dst}'")

    with tempfile.TemporaryDirectory(prefix="rsl-hpkg-") as tmp:
        stage = Path(tmp)
        for rel_dst, src in required_bins.items():
            copy_exec(src, stage / rel_dst)

        for vaapi_cand in (
            VMM_ROOT / "target/x86_64-unknown-linux-gnu/release/librsl_vaapi.so",
            VMM_ROOT / "target/release/librsl_vaapi.so",
        ):
            if vaapi_cand.is_file():
                copy_exec(vaapi_cand, stage / "data/rsl/rsl_drv_video.so")
                break

        # Ensure rsl-gui has its HVIF icon + app signature attached via xres (or pure-Python fallback).
        rsl_gui_staged = stage / "bin/rsl-gui"
        rsl_tray_staged = stage / "data/rsl/rsl-tray"
        gui_rsrc = renku_rel / "rsl_icon.rsrc"
        if not gui_rsrc.is_file():
            gui_rsrc = VMM_ROOT / "rsl-gui/native/rsl_icon.rsrc"
        xres_tool = find_xres_tool(DEFAULT_RENKU_SYSROOT)
        if gui_rsrc.is_file():
            if xres_tool is not None:
                subprocess.run(
                    [str(xres_tool), "-o", str(rsl_gui_staged), str(gui_rsrc)],
                    check=True,
                )
            elif b"BEOS:APP_SIG" not in rsl_gui_staged.read_bytes():
                rsrc_bytes = gui_rsrc.read_bytes()
                if not rsrc_bytes.startswith(b"RS\x00\x00") or len(rsrc_bytes) <= 4:
                    sys.exit(f"ERROR: invalid Haiku .rsrc header in '{gui_rsrc}'")
                if not rsl_gui_staged.read_bytes().startswith(b"\x7fELF"):
                    sys.exit(f"ERROR: expected ELF binary at '{rsl_gui_staged}'")
                with rsl_gui_staged.open("ab") as fh:
                    fh.write(rsrc_bytes[4:])

        # Verify both Deskbar tray replicant and GUI bridge embed their RenkuOS resources.
        verify_haiku_resources(rsl_tray_staged, b"application/x-vnd.RSL-Tray")
        verify_haiku_resources(rsl_gui_staged, b"application/x-vnd.RSL-GuiBridge")

        # Refresh BFS MIME attributes when running natively on RenkuOS / Haiku.
        mimeset = shutil.which("mimeset")
        if mimeset:
            subprocess.run(
                [mimeset, "-f", str(rsl_tray_staged), str(rsl_gui_staged)],
                check=False,
            )

        # Install user-session launch_daemon job (`data/user_launch/` is read by RenkuOS user launch_daemon)
        launch_src = VMM_ROOT / "packaging/rsl.launch"
        launch_dst = stage / "data/user_launch/rsl"
        launch_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(launch_src, launch_dst)

        # Install declarative RenkuShell Notification Center rules (non-world-writable regular file)
        notif_rules_src = VMM_ROOT / "packaging/rsl_notifications.json"
        if notif_rules_src.is_file():
            notif_rules_dst = stage / "settings/RenkuShell/notifications.d/rsl.json"
            notif_rules_dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(notif_rules_src, notif_rules_dst)
            notif_rules_dst.chmod(0o644)

        # Guest bootstrap initramfs (required for first-run QCOW2 auto-provisioning)
        if not args.no_bootstrap:
            bootstrap = VMM_ROOT / "target/rsl-bootstrap.cpio.gz"
            if not bootstrap.is_file():
                sys.exit(
                    f"ERROR: missing required guest bootstrap initramfs '{bootstrap}' "
                    "(run `python3 scripts/build_bootstrap_initrd.py -o target/rsl-bootstrap.cpio.gz` first, "
                    "or pass --no-bootstrap)"
                )
            shutil.copy2(bootstrap, stage / "data/rsl/rsl-bootstrap.cpio.gz")

        if not args.no_kernel:
            for kname in ("vmlinux-7.3.9", "vmlinux-6.6.14"):
                kernel = (VMM_ROOT / "kernels" / kname).resolve()
                if kernel.is_file():
                    shutil.copy2(kernel, stage / "data/rsl" / kname)
                    break

        # Optional VirGL 3D runtime libraries (libepoxy + libvirglrenderer) for VirtIO-GPU 3D
        renku_prefix_lib = VMM_ROOT / "scripts/vm_build/renku-prefix/lib"
        if renku_prefix_lib.is_dir():
            lib_dst = stage / "lib"
            for name in ("libepoxy.so.0.0.0", "libvirglrenderer.so.1.8.9"):
                src_lib = renku_prefix_lib / name
                if src_lib.is_file():
                    copy_exec(src_lib, lib_dst / name)
            if (lib_dst / "libepoxy.so.0.0.0").is_file():
                os.symlink("libepoxy.so.0.0.0", lib_dst / "libepoxy.so.0")
                os.symlink("libepoxy.so.0", lib_dst / "libepoxy.so")
            if (lib_dst / "libvirglrenderer.so.1.8.9").is_file():
                os.symlink("libvirglrenderer.so.1.8.9", lib_dst / "libvirglrenderer.so.1")
                os.symlink("libvirglrenderer.so.1", lib_dst / "libvirglrenderer.so")

        (stage / ".PackageInfo").write_text(
            PACKAGE_INFO_TEMPLATE.format(version=args.version), encoding="utf-8"
        )

        if out_hpkg.exists():
            out_hpkg.unlink()
        subprocess.run(
            [str(pkg_tool), "create", "-C", str(stage), str(out_hpkg)],
            check=True,
        )

    size_mib = out_hpkg.stat().st_size / (1024 * 1024)
    print(f"Built {out_hpkg} ({size_mib:.1f} MiB)")
    subprocess.run([str(pkg_tool), "list", str(out_hpkg)], check=True)


if __name__ == "__main__":
    main()
