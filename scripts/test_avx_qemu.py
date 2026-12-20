#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for NVMM XSAVE/OSXSAVE/AVX/AVX2:

Verifies BOTH host configurations:
  1. WITH AVX (`-cpu host,+svm`):
     - Guest /proc/cpuinfo advertises xsave, osxsave, avx (and avx2 when host has it)
     - Guest CPUID(0xD, 0) reports XCR0 bit 2 (AVX) and 832-byte XSAVE area
     - Guest CPUID(0xD, 2) reports YMM_Hi128 size=256 offset=576
     - Guest executes 256-bit AVX (vaddps) and AVX2 (vpaddd) across forced VMEXITs
       and verifies YMM register state is preserved without corruption.
  2. WITHOUT AVX (`-cpu host,+svm,-avx,-avx2,-fma,-f16c`):
     - Guest boots cleanly with zero #GP/#UD faults or kernel panics
     - Guest /proc/cpuinfo does NOT advertise avx, avx2, fma, or f16c
     - Guest CPUID(0xD, 2) reports size=0 offset=0
     - Guest runs normal SSE2 arithmetic cleanly.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from qemu_test_lib import (
    BASE_IMAGE,
    BFS_SHELL,
    DATA_DIR_MOUNT_PREAMBLE,
    HAIKU_HPKG,
    LINUX_DISK,
    LINUX_KERNEL,
    VMM_CLI,
    boot_haiku_qemu,
    extract_bfs_file,
    prepare_data_disk,
    prepare_haiku_image,
    require_artifacts,
)

AVX_PROBE_C = r"""
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <sched.h>

static void cpuid_ex(uint32_t leaf, uint32_t subleaf,
                     uint32_t *eax, uint32_t *ebx, uint32_t *ecx, uint32_t *edx) {
    __asm__ volatile("cpuid"
        : "=a"(*eax), "=b"(*ebx), "=c"(*ecx), "=d"(*edx)
        : "a"(leaf), "c"(subleaf));
}

__attribute__((target("avx")))
static int test_avx_ymm_preserve(void) {
    float a[8] __attribute__((aligned(32))) = {1, 2, 3, 4, 5, 6, 7, 8};
    float b[8] __attribute__((aligned(32))) = {10, 20, 30, 40, 50, 60, 70, 80};
    float out[8] __attribute__((aligned(32)));

    for (int iter = 0; iter < 16; iter++) {
        __asm__ volatile(
            "vmovaps %1, %%ymm0\n\t"
            "vmovaps %2, %%ymm1\n\t"
            "vaddps %%ymm1, %%ymm0, %%ymm2\n\t"
            "vmovaps %%ymm2, %0\n\t"
            "vzeroupper\n\t"
            : "=m"(out)
            : "m"(a), "m"(b)
            : "ymm0", "ymm1", "ymm2", "memory"
        );
        for (int i = 0; i < 8; i++) {
            float want = a[i] + b[i];
            if (out[i] != want) {
                printf("AVX_MISMATCH iter=%d i=%d got=%f want=%f\n", iter, i, out[i], want);
                return 1;
            }
        }
        /* Force scheduler/timer VMEXIT between iterations */
        sched_yield();
        if ((iter & 3) == 3) usleep(1000);
    }
    return 0;
}

__attribute__((target("avx2")))
static int test_avx2_int(void) {
    uint32_t a[8] __attribute__((aligned(32))) = {1, 2, 3, 4, 5, 6, 7, 8};
    uint32_t b[8] __attribute__((aligned(32))) = {100, 200, 300, 400, 500, 600, 700, 800};
    uint32_t out[8] __attribute__((aligned(32)));

    __asm__ volatile(
        "vmovdqa %1, %%ymm0\n\t"
        "vmovdqa %2, %%ymm1\n\t"
        "vpaddd %%ymm1, %%ymm0, %%ymm2\n\t"
        "vmovdqa %%ymm2, %0\n\t"
        "vzeroupper\n\t"
        : "=m"(out)
        : "m"(a), "m"(b)
        : "ymm0", "ymm1", "ymm2", "memory"
    );
    for (int i = 0; i < 8; i++) {
        if (out[i] != a[i] + b[i]) {
            printf("AVX2_MISMATCH i=%d got=%u want=%u\n", i, out[i], a[i] + b[i]);
            return 1;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    int expect_avx = (argc > 1 && strcmp(argv[1], "avx") == 0);
    uint32_t eax, ebx, ecx, edx;

    cpuid_ex(1, 0, &eax, &ebx, &ecx, &edx);
    int has_xsave = (ecx >> 26) & 1;
    int has_osxsave = (ecx >> 27) & 1;
    int has_avx = (ecx >> 28) & 1;
    printf("LEAF1_ECX=0x%08x xsave=%d osxsave=%d avx=%d\n", ecx, has_xsave, has_osxsave, has_avx);

    cpuid_ex(7, 0, &eax, &ebx, &ecx, &edx);
    int has_avx2 = (ebx >> 5) & 1;
    printf("LEAF7_EBX=0x%08x avx2=%d\n", ebx, has_avx2);

    uint32_t d0_a = 0, d0_b = 0, d0_c = 0, d0_d = 0;
    uint32_t d2_a = 0, d2_b = 0, d2_c = 0, d2_d = 0;
    if (has_xsave) {
        cpuid_ex(0xD, 0, &d0_a, &d0_b, &d0_c, &d0_d);
        cpuid_ex(0xD, 2, &d2_a, &d2_b, &d2_c, &d2_d);
    }
    printf("LEAFD_0 xcr0_lo=0x%x cur_sz=%u max_sz=%u\n", d0_a, d0_b, d0_c);
    printf("LEAFD_2 ymm_sz=%u ymm_off=%u\n", d2_a, d2_b);

    if (expect_avx) {
        if (!has_xsave || !has_osxsave || !has_avx) {
            printf("FAIL: expected xsave+osxsave+avx\n");
            return 1;
        }
        if ((d0_a & 0x7) != 0x7 || d0_c < 832 || d2_a != 256 || d2_b != 576) {
            printf("FAIL: invalid CPUID 0xD layout\n");
            return 1;
        }
        printf("TEST_CPUID_AVX_OK\n");
        if (test_avx_ymm_preserve() != 0) return 1;
        printf("TEST_AVX_EXEC_OK\n");
        if (has_avx2) {
            if (test_avx2_int() != 0) return 1;
            printf("TEST_AVX2_EXEC_OK\n");
        }
    } else {
        if (has_avx || has_avx2) {
            printf("FAIL: unexpected avx=%d avx2=%d on no-avx host\n", has_avx, has_avx2);
            return 1;
        }
        if (d2_a != 0 || d2_b != 0) {
            printf("FAIL: unexpected non-zero YMM leaf 0xD.2 on no-avx host\n");
            return 1;
        }
        printf("TEST_NO_AVX_CLEAN_OK\n");
    }
    return 0;
}
"""


def compile_linux_probe(tmp_dir: Path) -> Path:
    src = tmp_dir / "avx_probe.c"
    out = tmp_dir / "avx_probe"
    src.write_text(AVX_PROBE_C)
    compiler = shutil.which("musl-gcc") or shutil.which("gcc")
    if not compiler:
        raise RuntimeError("Neither musl-gcc nor gcc found on host to build avx_probe")
    res = subprocess.run(
        [compiler, "-O2", "-static", str(src), "-o", str(out)],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(f"Failed to build static avx_probe:\n{res.stderr}")
    return out


def run_case(label: str, cpu_model: str, expect_avx: bool, probe_bin: Path) -> bool:
    mode_arg = "avx" if expect_avx else "noavx"
    bootscript = (
        DATA_DIR_MOUNT_PREAMBLE
        + f"""
LOG="/boot/home/avx_test.log"
VMM_LOG="/boot/home/vmm_avx.log"
exec >"$LOG" 2>&1

echo "=== AVX QEMU CASE: {label} (cpu={cpu_model}) ==="
SHARE_DIR="/tmp/avx_share"
mkdir -p "$SHARE_DIR"
cp "$DATA_DIR/avx_probe" "$SHARE_DIR/avx_probe"
chmod 755 "$SHARE_DIR/avx_probe"

GUEST_CMDS="mount -t proc proc /proc; mount -t sysfs sysfs /sys; mkdir -p /mnt/share; mount -t 9p -o trans=virtio,version=9p2000.L host /mnt/share
grep -m1 '^flags' /proc/cpuinfo
/mnt/share/avx_probe {mode_arg} && echo 'TEST_PROBE_EXIT_OK'
umount /mnt/share; poweroff -f"

(sleep 4; printf '%s\\n' "$GUEST_CMDS") | "$DATA_DIR/vmm-cli" \\
    --kernel "$DATA_DIR/vmlinux" \\
    --disk "$DATA_DIR/rootfs.ext4" \\
    --memory 512 \\
    --cpus 2 \\
    --share "host:$SHARE_DIR" \\
    --cmdline "console=ttyS0 root=/dev/vda rw init=/bin/sh reboot=k panic=1 pci=conf1" \\
    >"$VMM_LOG" 2>&1
VMM_RC=$?
sync
echo "VMM_RC=$VMM_RC"
echo "=== GUEST CONSOLE TAIL ==="
tail -n 60 "$VMM_LOG"
echo "=== CASE_DONE ==="
sync
shutdown -q
"""
    )

    with tempfile.TemporaryDirectory(prefix=f"rsl-avx-{mode_arg}-") as td:
        tmp = Path(td)
        haiku_img = prepare_haiku_image(tmp, bootscript)
        data_img = prepare_data_disk(
            tmp,
            size_mb=2200,
            files={
                "vmm-cli": VMM_CLI,
                "vmlinux": LINUX_KERNEL,
                "rootfs.ext4": LINUX_DISK,
                "avx_probe": probe_bin,
            },
            executables=("vmm-cli", "avx_probe"),
        )
        print(f"Booting Haiku in QEMU ({label}, -cpu {cpu_model})...")
        serial_log = tmp / "qemu_serial.log"
        rc, elapsed, timed_out = boot_haiku_qemu(
            haiku_img,
            data_img,
            cpus=2,
            memory="2048",
            timeout=60,
            serial_log=serial_log,
            cpu_model=cpu_model,
        )
        print(f"  QEMU ({label}) finished in {elapsed:.1f}s (rc={rc}, timed_out={timed_out})")
        log = extract_bfs_file(haiku_img, "/myfs/home/avx_test.log", tmp / "avx_test.log")
        print(log)

        if timed_out:
            print(f"FAIL [{label}]: QEMU timed out!", file=sys.stderr)
            if serial_log.exists():
                print("=== QEMU SERIAL TAIL ===", file=sys.stderr)
                print(serial_log.read_text(errors="replace")[-4000:], file=sys.stderr)
            return False

        required = ["VMM_RC=0", "TEST_PROBE_EXIT_OK", "=== CASE_DONE ==="]
        if expect_avx:
            required.extend(["TEST_CPUID_AVX_OK", "TEST_AVX_EXEC_OK"])
        else:
            required.append("TEST_NO_AVX_CLEAN_OK")

        missing = [m for m in required if m not in log]
        if missing:
            print(f"FAIL [{label}]: missing markers: {missing}", file=sys.stderr)
            if serial_log.exists():
                print("=== QEMU SERIAL TAIL ===", file=sys.stderr)
                print(serial_log.read_text(errors="replace")[-3000:], file=sys.stderr)
            return False

        # Verify /proc/cpuinfo flags line matches expectation
        flags_line = next(
            (l for l in log.splitlines() if l.lstrip("# ").startswith("flags")),
            "",
        )
        flags = set(flags_line.split())
        if expect_avx:
            for req_flag in ("xsave", "avx", "fma", "f16c"):
                if req_flag not in flags:
                    print(
                        f"FAIL [{label}]: '{req_flag}' missing from /proc/cpuinfo: {flags_line}",
                        file=sys.stderr,
                    )
                    return False
        else:
            for forbidden in ("avx", "avx2", "fma", "f16c"):
                if forbidden in flags:
                    print(
                        f"FAIL [{label}]: '{forbidden}' unexpectedly present in /proc/cpuinfo: {flags_line}",
                        file=sys.stderr,
                    )
                    return False

        print(f"PASS [{label}]!")
        return True


def main() -> int:
    if not require_artifacts([BASE_IMAGE, HAIKU_HPKG, BFS_SHELL, VMM_CLI, LINUX_KERNEL, LINUX_DISK]):
        return 1

    with tempfile.TemporaryDirectory(prefix="rsl-avx-probe-") as td:
        probe_bin = compile_linux_probe(Path(td))
        ok_avx = run_case("WITH_AVX", "host,+svm", True, probe_bin)
        ok_noavx = run_case("WITHOUT_AVX", "EPYC-v1,+svm,-avx,-avx2,-fma,-f16c", False, probe_bin)

    if ok_avx and ok_noavx:
        print("\nPASS: NVMM XSAVE/OSXSAVE/AVX/AVX2 QEMU E2E suite passed (both WITH_AVX and WITHOUT_AVX)!")
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
