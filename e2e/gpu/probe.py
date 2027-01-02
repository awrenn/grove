"""Run inside the sandbox as the workload user. Requires Python and libcuda."""
import ctypes as c
import os

# JIT a single thread so a visible device alone cannot produce a pass.
PTX = b"""
.version 8.0
.target sm_80
.address_size 64
.visible .entry answer(.param .u64 dst) {
    .reg .u64 ptr;
    .reg .u32 val;
    ld.param.u64 ptr, [dst];
    mov.u32 val, 42;
    st.global.u32 [ptr], val;
    ret;
}
"""


def main():
    cuda = c.CDLL("libcuda.so.1")

    def call(name, *args):
        status = getattr(cuda, name)(*args)
        if status:
            raise RuntimeError(f"{name} failed with CUDA status {status}")

    call("cuInit", 0)
    count = c.c_int()
    call("cuDeviceGetCount", c.byref(count))
    if count.value != 1:
        raise RuntimeError(f"Expected one visible GPU, got {count.value}")
    device = c.c_int()
    call("cuDeviceGet", c.byref(device), 0)
    name = c.create_string_buffer(256)
    call("cuDeviceGetName", name, len(name), device)
    context = c.c_void_p()
    call("cuDevicePrimaryCtxRetain", c.byref(context), device)
    try:
        call("cuCtxSetCurrent", context)
        module, kernel = c.c_void_p(), c.c_void_p()
        call("cuModuleLoadData", c.byref(module), PTX)
        call("cuModuleGetFunction", c.byref(kernel), module, b"answer")
        address = c.c_uint64()
        result = c.c_uint32()
        size = c.c_size_t(c.sizeof(result))
        call("cuMemAlloc_v2", c.byref(address), size)
        call("cuMemsetD8_v2", address, 0, size)
        args = (c.c_void_p * 1)(c.addressof(address))
        call("cuLaunchKernel", kernel, 1, 1, 1, 1, 1, 1, 0, None, args, None)
        call("cuCtxSynchronize")
        call("cuMemcpyDtoH_v2", c.byref(result), address, size)
        call("cuMemFree_v2", address)
        call("cuModuleUnload", module)
        if result.value != 42:
            raise RuntimeError(f"Incorrect kernel result {result.value}")
        print(f"uid={os.getuid()} GPU={name.value.decode()} result={result.value}")
    finally:
        call("cuDevicePrimaryCtxRelease_v2", device)


if __name__ == "__main__":
    main()
