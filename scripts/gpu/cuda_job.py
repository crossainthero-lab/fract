#!/usr/bin/env python3
"""Keep the NVIDIA GPU busy with a hand-written PTX kernel, then verify the result.

Uses libcuda.so.1 via ctypes (standard library only, no nvcc). Each launch writes a
32-round LCG (mod 2^32) per element into a device buffer of --vram-mib MiB, until
--seconds has passed. Sampled results are copied back and checked against the same
arithmetic in Python. Exits non-zero on CUDA errors or mismatches. No CPU fallback.
"""
import argparse, ctypes, json, os, sys, time

ITERS, MAX_VRAM_MIB, BLOCK = 32, 6144, 256
LCG_A, LCG_C = 1664525, 1013904223
CHUNKS, CHUNK_LEN = 64, 64

PTX = """
.version 7.0
.target sm_70
.address_size 64
.visible .entry fill_mix(.param .u64 out_ptr, .param .u32 n, .param .u32 iters)
{
    .reg .pred %p<2>;
    .reg .b32 %r<12>;
    .reg .b64 %rd<4>;
    ld.param.u64 %rd1, [out_ptr];
    ld.param.u32 %r1, [n];
    ld.param.u32 %r2, [iters];
    mov.u32 %r3, %ctaid.x;
    mov.u32 %r4, %ntid.x;
    mov.u32 %r5, %tid.x;
    mad.lo.u32 %r6, %r3, %r4, %r5;
    setp.ge.u32 %p1, %r6, %r1;
    @%p1 bra DONE;
    mov.u32 %r7, %r6;
    mov.u32 %r8, 0;
    mov.u32 %r9, 1664525;
    mov.u32 %r10, 1013904223;
LOOP:
    setp.ge.u32 %p1, %r8, %r2;
    @%p1 bra STORE;
    mul.lo.u32 %r7, %r7, %r9;
    add.u32 %r7, %r7, %r10;
    add.u32 %r8, %r8, 1;
    bra LOOP;
STORE:
    mul.wide.u32 %rd2, %r6, 4;
    add.s64 %rd3, %rd1, %rd2;
    st.global.u32 [%rd3], %r7;
DONE:
    ret;
}
"""


def die(msg):
    print(f"cuda_job: ERROR: {msg}", file=sys.stderr)
    sys.exit(1)


def check(lib, rc, what):
    if rc != 0:
        text = ctypes.c_char_p()
        lib.cuGetErrorString(rc, ctypes.byref(text))
        die(f"{what} failed: CUDA error {rc} ({(text.value or b'unknown').decode()})")


def expected(idx):
    x = idx
    for _ in range(ITERS):
        x = (x * LCG_A + LCG_C) & 0xFFFFFFFF
    return x


def main():
    ap = argparse.ArgumentParser(description="Busy-GPU CUDA workload with result verification.")
    ap.add_argument("--seconds", type=float, default=20.0, help="how long to keep the GPU busy")
    ap.add_argument("--vram-mib", type=int, default=2048, help="device memory to allocate and touch")
    args = ap.parse_args()
    if args.seconds <= 0 or not 1 <= args.vram_mib <= MAX_VRAM_MIB:
        die(f"--seconds must be positive and --vram-mib between 1 and {MAX_VRAM_MIB}")

    try:
        lib = ctypes.CDLL("libcuda.so.1")
    except OSError as exc:
        die(f"cannot load libcuda.so.1: {exc}")
    check(lib, lib.cuInit(0), "cuInit")
    dev, name_buf = ctypes.c_int(), ctypes.create_string_buffer(256)
    check(lib, lib.cuDeviceGet(ctypes.byref(dev), 0), "cuDeviceGet (no GPU visible?)")
    check(lib, lib.cuDeviceGetName(name_buf, 256, dev), "cuDeviceGetName")
    device = name_buf.value.decode()

    ctx, module, func = ctypes.c_void_p(), ctypes.c_void_p(), ctypes.c_void_p()
    dptr = ctypes.c_uint64(0)
    try:
        check(lib, lib.cuCtxCreate_v2(ctypes.byref(ctx), 0, dev), "cuCtxCreate")
        check(lib, lib.cuModuleLoadData(ctypes.byref(module), ctypes.c_char_p(PTX.encode() + b"\0")),
              "cuModuleLoadData")
        check(lib, lib.cuModuleGetFunction(ctypes.byref(func), module, b"fill_mix"), "cuModuleGetFunction")

        n = args.vram_mib * 1024 * 1024 // 4
        nbytes = n * 4
        check(lib, lib.cuMemAlloc_v2(ctypes.byref(dptr), ctypes.c_size_t(nbytes)),
              f"cuMemAlloc of {args.vram_mib} MiB")
        out_p, n_p, it_p = ctypes.c_uint64(dptr.value), ctypes.c_uint32(n), ctypes.c_uint32(ITERS)
        params = (ctypes.c_void_p * 3)(ctypes.addressof(out_p), ctypes.addressof(n_p), ctypes.addressof(it_p))
        grid = (n + BLOCK - 1) // BLOCK

        launches = 0
        t0 = time.monotonic()
        while time.monotonic() - t0 < args.seconds or launches == 0:
            check(lib, lib.cuLaunchKernel(func, grid, 1, 1, BLOCK, 1, 1, 0, None, params, None), "cuLaunchKernel")
            check(lib, lib.cuCtxSynchronize(), "cuCtxSynchronize")
            launches += 1
        elapsed = time.monotonic() - t0

        # Copy back evenly spaced chunks of the final buffer and compare with Python.
        stride, buf = n // CHUNKS, (ctypes.c_uint32 * CHUNK_LEN)()
        checksum, mismatches = 0, 0
        for c in range(CHUNKS):
            start = c * stride
            check(lib, lib.cuMemcpyDtoH_v2(buf, ctypes.c_uint64(dptr.value + start * 4),
                                           ctypes.c_size_t(CHUNK_LEN * 4)), "cuMemcpyDtoH")
            for j in range(CHUNK_LEN):
                checksum = (checksum + buf[j]) & 0xFFFFFFFF
                if buf[j] != expected(start + j):
                    mismatches += 1
                    if mismatches <= 5:
                        print(f"mismatch at {start + j}: gpu={buf[j]} cpu={expected(start + j)}", file=sys.stderr)
    finally:
        if dptr.value:
            lib.cuMemFree_v2(dptr)
        if module.value:
            lib.cuModuleUnload(module)
        if ctx.value:
            lib.cuCtxDestroy_v2(ctx)

    verified = mismatches == 0
    print(f"device: {device}\nbytes allocated: {nbytes} ({args.vram_mib} MiB)")
    print(f"kernel launches: {launches}\nelements processed: {n * launches}")
    print(f"elapsed seconds: {elapsed:.2f}")
    print(f"verification: {'PASS' if verified else f'FAIL ({mismatches} mismatches)'}")
    print(f"result checksum: {checksum}")

    out_dir = os.environ.get("FRACT_OUTPUT_DIR")
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
        result = {"device": device, "vram_mib": args.vram_mib, "launches": launches,
                  "seconds": round(elapsed, 3), "verified": verified, "result_checksum": checksum}
        with open(os.path.join(out_dir, "cuda_result.json"), "w") as fh:
            json.dump(result, fh, indent=2)

    if not verified:
        die(f"GPU results differ from CPU reference in {mismatches} of {CHUNKS * CHUNK_LEN} sampled elements")


if __name__ == "__main__":
    main()
