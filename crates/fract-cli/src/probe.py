# Run by `fract verify` inside a rented job. Computes on the GPU something the
# client chose and can check, and reports what the GPU says it is.
# Arguments: NONCE ALLOC_MIB POSITION...
import ctypes, json, os, sys, time

ITERS, BLOCK = 32, 256
PTX = b"""
.version 7.0
.target sm_70
.address_size 64
.visible .entry probe(.param .u64 out_ptr, .param .u32 n, .param .u32 nonce)
{
    .reg .pred %p<2>;
    .reg .b32 %r<12>;
    .reg .b64 %rd<4>;
    ld.param.u64 %rd1, [out_ptr];
    ld.param.u32 %r1, [n];
    ld.param.u32 %r2, [nonce];
    mov.u32 %r3, %ctaid.x;
    mov.u32 %r4, %ntid.x;
    mov.u32 %r5, %tid.x;
    mad.lo.u32 %r6, %r3, %r4, %r5;
    setp.ge.u32 %p1, %r6, %r1;
    @%p1 bra DONE;
    xor.b32 %r7, %r6, %r2;
    mov.u32 %r8, 0;
LOOP:
    mul.lo.u32 %r7, %r7, 1664525;
    add.u32 %r7, %r7, 1013904223;
    add.u32 %r8, %r8, 1;
    setp.lt.u32 %p1, %r8, 32;
    @%p1 bra LOOP;
    mul.wide.u32 %rd2, %r6, 4;
    add.s64 %rd3, %rd1, %rd2;
    st.global.u32 [%rd3], %r7;
DONE:
    ret;
}
\0"""


def check(lib, rc, what):
    if rc != 0:
        sys.exit(f"{what} failed with CUDA error {rc}")


def main():
    nonce, alloc_mib = int(sys.argv[1]), int(sys.argv[2])
    positions = [int(p) for p in sys.argv[3:]]
    lib = ctypes.CDLL("libcuda.so.1")
    check(lib, lib.cuInit(0), "cuInit")
    dev, name = ctypes.c_int(), ctypes.create_string_buffer(256)
    check(lib, lib.cuDeviceGet(ctypes.byref(dev), 0), "finding a GPU")
    check(lib, lib.cuDeviceGetName(name, 256, dev), "cuDeviceGetName")
    total = ctypes.c_size_t()
    check(lib, lib.cuDeviceTotalMem_v2(ctypes.byref(total), dev), "cuDeviceTotalMem")
    context, module, kernel = ctypes.c_void_p(), ctypes.c_void_p(), ctypes.c_void_p()
    check(lib, lib.cuCtxCreate_v2(ctypes.byref(context), 0, dev), "cuCtxCreate")
    check(lib, lib.cuModuleLoadData(ctypes.byref(module), ctypes.c_char_p(PTX)), "loading the kernel")
    check(lib, lib.cuModuleGetFunction(ctypes.byref(kernel), module, b"probe"), "finding the kernel")

    n = alloc_mib * 1024 * 1024 // 4
    memory = ctypes.c_uint64(0)
    check(lib, lib.cuMemAlloc_v2(ctypes.byref(memory), ctypes.c_size_t(n * 4)), f"allocating {alloc_mib} MiB")
    a, b, c = ctypes.c_uint64(memory.value), ctypes.c_uint32(n), ctypes.c_uint32(nonce)
    params = (ctypes.c_void_p * 3)(ctypes.addressof(a), ctypes.addressof(b), ctypes.addressof(c))
    launches, started = 0, time.monotonic()
    while launches == 0 or time.monotonic() - started < 3:
        check(lib, lib.cuLaunchKernel(kernel, (n + BLOCK - 1) // BLOCK, 1, 1, BLOCK, 1, 1, 0, None, params, None),
              "running the kernel")
        check(lib, lib.cuCtxSynchronize(), "waiting for the kernel")
        launches += 1
    seconds = time.monotonic() - started

    values, one = [], (ctypes.c_uint32 * 1)()
    for p in positions:
        check(lib, lib.cuMemcpyDtoH_v2(one, ctypes.c_uint64(memory.value + 4 * (p % n)), ctypes.c_size_t(4)),
              "reading a result")
        values.append(one[0])
    lib.cuMemFree_v2(memory)
    with open(os.path.join(os.environ["FRACT_OUTPUT_DIR"], "probe.json"), "w") as f:
        json.dump({
            "device": name.value.decode(), "memory_mb": total.value >> 20, "allocated_mb": alloc_mib,
            "giga_iterations_per_second": round(n * ITERS * launches / seconds / 1e9, 1), "values": values,
        }, f)


main()
