#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Shared harness helpers for RenkuOS / Haiku nested-SVM QEMU E2E functional tests."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Iterable, Mapping, Sequence


def _env_path(var: str, default: Path) -> Path:
    val = os.environ.get(var, "").strip()
    return Path(val) if val else default


def resolve_renku_branch_worktree(haiku_repo: Path, branch: str) -> Path:
    """Resolve a git branch name (or worktree path) in `haiku_repo` to its worktree directory."""
    candidate = Path(branch)
    if candidate.is_dir() and (candidate / "generated.x86_64").is_dir():
        return candidate

    res = subprocess.run(
        ["git", "-C", str(haiku_repo), "worktree", "list", "--porcelain"],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"Failed to list git worktrees in {haiku_repo}: {res.stderr.strip()}"
        )

    worktrees: list[tuple[Path, str]] = []
    cur_path: Path | None = None
    for line in res.stdout.splitlines():
        if line.startswith("worktree "):
            cur_path = Path(line[len("worktree ") :].strip())
        elif line.startswith("branch ") and cur_path is not None:
            ref = line[len("branch ") :].strip()
            short = ref.removeprefix("refs/heads/")
            worktrees.append((cur_path, short))

    # Exact branch match first, then '_'/'-' normalized match (e.g. renku_reverse_venus -> renku-reverse-venus).
    for wt_path, wt_branch in worktrees:
        if wt_branch == branch:
            return wt_path
    norm = branch.replace("_", "-")
    for wt_path, wt_branch in worktrees:
        if wt_branch.replace("_", "-") == norm:
            return wt_path

    available = ", ".join(f"{b} ({p})" for p, b in worktrees) or "(none)"
    raise RuntimeError(
        f"No checked-out git worktree for branch '{branch}' in {haiku_repo}. "
        f"Available worktrees: {available}"
    )


VMM_ROOT = Path(__file__).resolve().parent.parent
HAIKU_ROOT = VMM_ROOT.parent
HAIKU_NVMM = _env_path("RENKU_SYSROOT", HAIKU_ROOT / "haiku-nvmm")

_RENKU_BRANCH = os.environ.get("RENKU_TEST_BRANCH", "").strip()
HAIKU_IMAGE_ROOT = (
    resolve_renku_branch_worktree(HAIKU_NVMM, _RENKU_BRANCH)
    if _RENKU_BRANCH
    else HAIKU_NVMM
)

BASE_IMAGE = _env_path(
    "RENKU_TEST_BASE_IMAGE", HAIKU_IMAGE_ROOT / "generated.x86_64/haiku-nightly.image"
)
HAIKU_HPKG = _env_path(
    "RENKU_TEST_HAIKU_HPKG",
    HAIKU_IMAGE_ROOT
    / "generated.x86_64/objects/haiku/x86_64/packaging/packages/haiku.hpkg",
)
BFS_SHELL = _env_path(
    "RENKU_TEST_BFS_SHELL",
    HAIKU_IMAGE_ROOT
    / "generated.x86_64/objects/linux/x86_64/release/tools/bfs_shell/bfs_shell",
)
HAIKU_GCC = HAIKU_NVMM / "generated.x86_64/cross-tools-x86_64/bin/x86_64-unknown-haiku-gcc"
DEVEL_LIB = (
    HAIKU_NVMM
    / "generated.x86_64/objects/haiku/x86_64/packaging/packages_build/regular/hpkg_-haiku_devel.hpkg/contents/develop/lib"
)
SYS_LIB = (
    HAIKU_NVMM
    / "generated.x86_64/objects/haiku/x86_64/packaging/packages_build/regular/hpkg_-haiku.hpkg/contents/lib"
)
SYS_INC = (
    HAIKU_NVMM
    / "generated.x86_64/objects/haiku/x86_64/packaging/packages_build/regular/hpkg_-haiku_devel.hpkg/contents/develop/headers"
)

VMM_CLI = VMM_ROOT / "target/x86_64-unknown-haiku/release/vmm-cli"
RSLD_BIN = VMM_ROOT / "target/x86_64-unknown-haiku/release/rsld"
RSL_BIN = VMM_ROOT / "target/x86_64-unknown-haiku/release/rsl"
RSL_GUI = VMM_ROOT / "target/x86_64-unknown-haiku/release/rsl-gui"
GUI_VERIFIER = VMM_ROOT / "target/x86_64-unknown-haiku/release/gui-verifier"
RSL_AGENT = VMM_ROOT / "target/x86_64-unknown-linux-musl/release/rsl-agent"
WL_DEMO = VMM_ROOT / "target/wl_demo"
BOOTSTRAP_INITRD = VMM_ROOT / "target/rsl-bootstrap.cpio.gz"

LINUX_KERNEL = _env_path(
    "RENKU_TEST_LINUX_KERNEL", VMM_ROOT / "kernels/vmlinux-6.6.14"
).resolve()
LINUX_DISK = _env_path("RENKU_TEST_LINUX_DISK", VMM_ROOT / "kernels/ubuntu-jammy.ext4")

# Standard Haiku UserBootscript preamble that locates and mounts the secondary
# `vmm-data` BFS disk and sets DATA_DIR.
DATA_DIR_MOUNT_PREAMBLE = r"""#!/bin/sh
sleep 2
mkdir -p /boot/home/vmm-data
DATA_DIR=""
for _try in 1 2 3 4 5 6 7 8; do
    if [ -x /vmm-data/vmm-cli ]; then
        DATA_DIR="/vmm-data"
        break
    fi
    for dev in /dev/disk/virtual/virtio_block/*/raw /dev/disk/scsi/*/*/*/raw /dev/disk/ata/*/*/*/raw; do
        [ -e "$dev" ] || continue
        mount -t bfs "$dev" /boot/home/vmm-data 2>/dev/null || true
        if [ -x /boot/home/vmm-data/vmm-cli ]; then
            DATA_DIR="/boot/home/vmm-data"
            break
        fi
    done
    [ -n "$DATA_DIR" ] && break
    sleep 1
done

if [ -z "$DATA_DIR" ]; then
    echo "ERROR: vmm-data disk not found" >/boot/home/qemu_err.log
    sync
    shutdown -q
    exit 1
fi
"""


def require_artifacts(paths: Iterable[Path]) -> bool:
    """Return True if all required paths exist; print missing paths to stderr."""
    ok = True
    for p in paths:
        if not p.exists():
            print(f"ERROR: missing required artifact: {p}", file=sys.stderr)
            ok = False
    return ok


def run_bfs_shell(img: Path, commands: str) -> str:
    """Execute bfs_shell commands against a BFS image, failing on errors."""
    res = subprocess.run(
        [str(BFS_SHELL), str(img)],
        input=commands.replace("quit\n", "sync\nquit\n"),
        text=True,
        capture_output=True,
        check=False,
    )
    err_lines = [
        line
        for line in (res.stdout + "\n" + res.stderr).splitlines()
        if "Error:" in line and "Unmounting FS failed" not in line
    ]
    if err_lines or (res.returncode != 0 and "Unmounting FS failed" not in res.stderr):
        raise RuntimeError(
            f"bfs_shell failed on {img}: {err_lines}\n{res.stdout}\n{res.stderr}"
        )
    return res.stdout


def extract_bfs_file(img: Path, bfs_path: str, host_dst: Path) -> str:
    """Extract a file from a BFS image and return its UTF-8 text."""
    res = subprocess.run(
        [str(BFS_SHELL), str(img)],
        input=f"cp {bfs_path} :{host_dst}\nquit\n",
        text=True,
        capture_output=True,
        check=False,
    )
    if host_dst.exists():
        return host_dst.read_text(errors="replace")
    return f"<missing {bfs_path}: {res.stdout} {res.stderr}>"


def prepare_haiku_image(tmp_dir: Path, user_bootscript: str) -> Path:
    """Create an ephemeral Haiku boot image with latest haiku.hpkg and UserBootscript."""
    haiku_img = tmp_dir / "haiku-test.image"
    boot_script = tmp_dir / "UserBootscript"
    locale_settings = tmp_dir / "Locale settings"

    boot_script.write_text(user_bootscript)
    locale_settings.write_text("\n")
    shutil.copyfile(BASE_IMAGE, haiku_img)

    ls_res = subprocess.run(
        [str(BFS_SHELL), str(haiku_img)],
        input="ls /myfs/system/packages\nquit\n",
        text=True,
        capture_output=True,
        check=False,
    )
    old_hpkg = next(
        (
            tok
            for tok in ls_res.stdout.split()
            if tok.startswith("haiku-r1") and tok.endswith(".hpkg")
        ),
        None,
    )
    rm_cmd = f"rm /myfs/system/packages/{old_hpkg}\n" if old_hpkg else ""
    run_bfs_shell(
        haiku_img,
        f"{rm_cmd}"
        f"cp :{HAIKU_HPKG} /myfs/system/packages/haiku.hpkg\n"
        f'cp ":{locale_settings}" "/myfs/home/config/settings/Locale settings"\n'
        f"rm /myfs/home/config/settings/boot/UserBootscript\n"
        f"cp :{boot_script} /myfs/home/config/settings/boot/UserBootscript\n"
        f"chmod 755 /myfs/home/config/settings/boot/UserBootscript\n"
        f"quit\n",
    )
    return haiku_img


def prepare_data_disk(
    tmp_dir: Path,
    size_mb: int,
    files: Mapping[str, Path],
    executables: Iterable[str] = (),
) -> Path:
    """Create and populate a BFS `vmm-data` disk image."""
    data_img = tmp_dir / "vmm-data.bfs"
    with open(data_img, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)

    init_res = subprocess.run(
        [str(BFS_SHELL), "--initialize", str(data_img), "vmm-data"],
        input="quit\n",
        text=True,
        capture_output=True,
        check=False,
    )
    if init_res.returncode != 0 and "Unmounting FS failed" not in init_res.stderr:
        raise RuntimeError(
            f"Failed to initialize vmm-data BFS image: {init_res.stdout}\n{init_res.stderr}"
        )

    exec_set = set(executables)
    cmds: list[str] = []
    for name, src in files.items():
        cmds.append(f"cp :{src} /myfs/{name}")
        if name in exec_set:
            cmds.append(f"chmod 755 /myfs/{name}")
    cmds.append("quit")
    run_bfs_shell(data_img, "\n".join(cmds) + "\n")
    return data_img


def compile_haiku_c_helper(
    src_code: str,
    name: str,
    tmp_dir: Path,
    extra_libs: Sequence[str] = ("-lnetwork",),
) -> Path:
    """Cross-compile a tiny standalone C helper for Haiku x86_64."""
    src_path = tmp_dir / f"{name}.c"
    bin_path = tmp_dir / name
    src_path.write_text(src_code)
    cmd = [
        str(HAIKU_GCC),
        "-O2",
        f"--sysroot={DEVEL_LIB.parent.parent}",
        f"-I{SYS_INC}",
        f"-I{SYS_INC}/posix",
        f"-I{SYS_INC}/os",
        f"-I{SYS_INC}/os/support",
        f"-I{SYS_INC}/os/kernel",
        f"-I{SYS_INC}/bsd",
        f"-B{DEVEL_LIB}",
        f"-L{SYS_LIB}",
        f"-L{DEVEL_LIB}",
        f"-Wl,-rpath-link,{SYS_LIB}",
        str(src_path),
        *extra_libs,
        "-o",
        str(bin_path),
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(f"Failed compiling Haiku C helper {name}:\n{res.stderr}")
    return bin_path


def boot_haiku_qemu(
    haiku_img: Path,
    data_img: Path,
    *,
    cpus: int = 4,
    memory: str = "2048",
    timeout: int = 150,
    serial_log: Path | None = None,
    cpu_model: str = "host,+svm",
) -> tuple[int | None, float, bool]:
    """Boot Haiku in QEMU with KVM + nested AMD SVM.

    Returns (returncode, elapsed_seconds, timed_out).
    """
    serial_arg = f"file:{serial_log}" if serial_log is not None else "none"
    cmd = [
        "qemu-system-x86_64",
        "-enable-kvm",
        "-cpu",
        cpu_model,
        "-smp",
        str(cpus),
        "-m",
        str(memory),
        "-drive",
        f"file={haiku_img},format=raw,if=virtio",
        "-drive",
        f"file={data_img},format=raw,if=virtio",
        "-display",
        "none",
        "-serial",
        serial_arg,
        "-no-reboot",
    ]
    t0 = time.monotonic()
    timed_out = False
    rc: int | None = None
    try:
        res = subprocess.run(cmd, timeout=timeout, check=False)
        rc = res.returncode
    except subprocess.TimeoutExpired:
        timed_out = True
    return rc, time.monotonic() - t0, timed_out
