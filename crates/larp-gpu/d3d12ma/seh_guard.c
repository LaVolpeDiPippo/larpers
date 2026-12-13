// AMD compiler guard adapted from the VODKA v0.7.0 SEH helper.
// Keep the complete SEH frame in C: an exception must never unwind through Rust.
#define COBJMACROS
#include <windows.h>
#include <d3d12.h>
#include <stdint.h>

typedef struct LarpCompilerFault {
    uintptr_t instruction;
    uintptr_t module_base;
    uintptr_t read_address;
} LarpCompilerFault;

// Catch only near-null READ access violations originating in amdxc64.dll.
// Writes, execution faults, other modules and noncontinuable exceptions are
// left to the operating system's normal exception handling.
static int larp_compiler_filter(const EXCEPTION_RECORD *record,
                                HMODULE compiler,
                                LarpCompilerFault *fault) {
    MEMORY_BASIC_INFORMATION region;
    if (!compiler || !record ||
        record->ExceptionCode != EXCEPTION_ACCESS_VIOLATION ||
        record->ExceptionFlags != 0 ||
        record->NumberParameters < 2 ||
        record->ExceptionInformation[0] != 0 ||
        record->ExceptionInformation[1] >= 0x10000 ||
        !VirtualQuery(record->ExceptionAddress, &region, sizeof(region)) ||
        region.Type != MEM_IMAGE ||
        region.AllocationBase != (void *)compiler) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    fault->instruction = (uintptr_t)record->ExceptionAddress;
    fault->module_base = (uintptr_t)compiler;
    fault->read_address = record->ExceptionInformation[1];
    return EXCEPTION_EXECUTE_HANDLER;
}

static int filter(EXCEPTION_POINTERS *ep, LarpCompilerFault *fault) {
    if (!ep || !ep->ExceptionRecord ||
        ep->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    return larp_compiler_filter(ep->ExceptionRecord,
                                GetModuleHandleW(L"amdxc64.dll"), fault);
}

#define GUARDED_CREATE(name, device_type, desc_type, method)                    \
    HRESULT name(device_type *device, const desc_type *desc, REFIID iid,       \
                 void **out, LarpCompilerFault *fault) {                        \
        __try {                                                                 \
            return method(device, desc, iid, out);                              \
        } __except (filter(GetExceptionInformation(), fault)) {                 \
            *out = NULL;                                                        \
            return E_FAIL;                                                      \
        }                                                                       \
    }

GUARDED_CREATE(larp_guard_compute, ID3D12Device,
               D3D12_COMPUTE_PIPELINE_STATE_DESC,
               ID3D12Device_CreateComputePipelineState)
GUARDED_CREATE(larp_guard_graphics, ID3D12Device,
               D3D12_GRAPHICS_PIPELINE_STATE_DESC,
               ID3D12Device_CreateGraphicsPipelineState)
GUARDED_CREATE(larp_guard_stream, ID3D12Device2,
               D3D12_PIPELINE_STATE_STREAM_DESC,
               ID3D12Device2_CreatePipelineState)
