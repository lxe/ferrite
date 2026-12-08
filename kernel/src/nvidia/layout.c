/*
 * NVIDIA ABI probe, compiled and run on the build host by build.rs.
 *
 * Every NVIDIA struct offset, struct size, enum value, flag bit and version
 * string the Rust side needs comes from here, read out of the NVIDIA headers
 * that nv-kernel.o and nv-modeset-kernel.o were built from. build.rs writes
 * the output to OUT_DIR/nv_layout.rs; src/nvidia/layout.rs includes it.
 *
 * Macros (probe/probe.h):
 *   F(name, ty, T, member)   Field<ty> at offsetof(T, member). Fails to compile
 *                            unless the member is exactly sizeof(ty) bytes, so a
 *                            field NVIDIA widens or narrows breaks the build
 *                            instead of corrupting memory.
 *   O(name, T, member)       byte offset (usize) of a nested struct or array
 *   L(name, T, member)       byte length (usize) of a member (char arrays, buffers)
 *   S(name, T)               sizeof(T) (usize)
 *   V(name, ty, expr)        constant value; rustc rejects it if it does not fit ty
 *   FLAG(name, ty, T, fl, bf) mask of bitfield T.fl.bf within T.fl, found by
 *                            setting the bit and reading the bytes back
 */
#if !defined(__x86_64__) || !defined(__LP64__) || !defined(__ORDER_LITTLE_ENDIAN__)
#error "layout.c must run on an x86-64 LP64 host: it measures the target's struct layout"
#endif

#include "probe.h"

/* Linux _IOC encoding (asm-generic, also x86), for NVKMS_IOCTL_IOWR. */
#ifndef _IOWR
#define _IOC(dir, type, nr, size) (((dir) << 30) | ((size) << 16) | ((type) << 8) | (nr))
#define _IOWR(type, nr, T) _IOC(3U, (type), (nr), sizeof(T))
#endif

/* nvUnixVersion.h only asks for a UNIX platform define; set it just for this header. */
#define NV_LINUX
#include "nvUnixVersion.h"
#undef NV_LINUX
#include "nv.h"
#include "nv-ioctl.h"
#include "nv-ioctl-numa.h"
#include "nv-ioctl-numbers.h"
#include "nv-gpu-info.h"
#include "nv_escape.h"
#include "os-interface.h"
#include "os/nv_memory_type.h"
#include "nvstatus.h"
#include "uvm_linux_ioctl.h"
#include "nvkms.h"
#include "nvkms-ioctl.h"
#include "nvkms-kapi.h"
#include "nv_drm_common_ioctl.h"

typedef struct NvKmsKapiDisplayMode KapiMode;
typedef struct NvKmsKapiHeadRequestedConfig KapiHeadCfg;
typedef struct NvKmsKapiHeadModeSetConfig KapiHeadModeCfg;
typedef struct NvKmsKapiLayerRequestedConfig KapiLayerCfg;
typedef struct NvKmsKapiCreateSurfaceParams KapiCreateSurf;

int main(void)
{
    printf("pub const NV_VERSION: &str = \"%s\";\n", NV_VERSION_STRING);
    printf("pub const NV_VERSION_CSTR: &[u8] = b\"%s\\0\";\n", NV_VERSION_STRING);

    /* NV_STATUS codes (nvstatuscodes.h) */
    V("NV_OK", u32, NV_OK);
    V("NV_ERR_GENERIC", u32, NV_ERR_GENERIC);
    V("NV_ERR_ILLEGAL_ACTION", u32, NV_ERR_ILLEGAL_ACTION);
    V("NV_ERR_INVALID_ADDRESS", u32, NV_ERR_INVALID_ADDRESS);
    V("NV_ERR_INVALID_ARGUMENT", u32, NV_ERR_INVALID_ARGUMENT);
    V("NV_ERR_INVALID_COMMAND", u32, NV_ERR_INVALID_COMMAND);
    V("NV_ERR_INVALID_LOCK_STATE", u32, NV_ERR_INVALID_LOCK_STATE);
    V("NV_ERR_INVALID_STATE", u32, NV_ERR_INVALID_STATE);
    V("NV_ERR_NO_MEMORY", u32, NV_ERR_NO_MEMORY);
    V("NV_ERR_NOT_SUPPORTED", u32, NV_ERR_NOT_SUPPORTED);
    V("NV_ERR_TIMEOUT", u32, NV_ERR_TIMEOUT);

    /* nv_state_t */
    S("NV_STATE_SIZE", nv_state_t);
    F("NV_STATE_OS_STATE", ptr, nv_state_t, os_state);
    F("NV_STATE_FLAGS", u32, nv_state_t, flags);
    F("NV_STATE_GPU_ID", u32, nv_state_t, gpu_id);
    F("NV_STATE_CPU_NUMA_NODE_ID", i32, nv_state_t, cpu_numa_node_id);
    O("NV_STATE_PCI_INFO", nv_state_t, pci_info);
    F("NV_STATE_SUBSYSTEM_ID", u16, nv_state_t, subsystem_id);
    F("NV_STATE_SUBSYSTEM_VENDOR", u16, nv_state_t, subsystem_vendor);
    F("NV_STATE_HANDLE", ptr, nv_state_t, handle);
    O("NV_STATE_BARS", nv_state_t, bars);
    F("NV_STATE_REGS", ptr, nv_state_t, regs);
    F("NV_STATE_FB", ptr, nv_state_t, fb);
    F("NV_STATE_INTERRUPT_LINE", u32, nv_state_t, interrupt_line);
    F("NV_STATE_DMA_MASK", u64, nv_state_t, dma_mask);
    F("NV_STATE_PRIMARY_VGA", u8, nv_state_t, primary_vga);
    F("NV_STATE_RC_TIMER_ENABLED", u32, nv_state_t, rc_timer_enabled);
    F("NV_STATE_DMA_DEV", ptr, nv_state_t, dma_dev);
    F("NV_STATE_QUEUE", ptr, nv_state_t, queue);
    F("NV_STATE_REQUEST_FIRMWARE", u8, nv_state_t, request_firmware);
    O("NV_STATE_VBIOS_VERSION", nv_state_t, cached_gpu_info.vbios_version);
    L("NV_STATE_VBIOS_VERSION_LEN", nv_state_t, cached_gpu_info.vbios_version);

    /* nv_state_t::flags bits */
    V("NV_FLAG_INITIALIZED", u32, NV_FLAG_INITIALIZED);
    V("NV_FLAG_CONTROL", u32, NV_FLAG_CONTROL);
    V("NV_FLAG_USES_MSI", u32, NV_FLAG_USES_MSI);
    V("NV_FLAG_USES_MSIX", u32, NV_FLAG_USES_MSIX);

    /* nv_pci_info_t */
    S("NV_PCI_INFO_SIZE", nv_pci_info_t);
    F("NV_PCI_INFO_DOMAIN", u32, nv_pci_info_t, domain);
    F("NV_PCI_INFO_BUS", u8, nv_pci_info_t, bus);
    F("NV_PCI_INFO_SLOT", u8, nv_pci_info_t, slot);
    F("NV_PCI_INFO_FUNCTION", u8, nv_pci_info_t, function);
    F("NV_PCI_INFO_VENDOR_ID", u16, nv_pci_info_t, vendor_id);
    F("NV_PCI_INFO_DEVICE_ID", u16, nv_pci_info_t, device_id);

    /* nv_aperture_t and BAR indices */
    S("NV_APERTURE_SIZE", nv_aperture_t);
    F("NV_APERTURE_CPU_ADDRESS", u64, nv_aperture_t, cpu_address);
    F("NV_APERTURE_LEN", u64, nv_aperture_t, size);
    F("NV_APERTURE_OFFSET", u32, nv_aperture_t, offset);
    V("NV_GPU_NUM_BARS", usize, NV_GPU_NUM_BARS);
    V("NV_GPU_BAR_INDEX_REGS", usize, NV_GPU_BAR_INDEX_REGS);
    V("NV_GPU_BAR_INDEX_FB", usize, NV_GPU_BAR_INDEX_FB);

    /* nv_gpu_info_t (nvkms_enumerate_gpus) */
    S("NV_GPU_INFO_SIZE", nv_gpu_info_t);
    F("NV_GPU_INFO_GPU_ID", u32, nv_gpu_info_t, gpu_id);
    F("NV_GPU_INFO_PCI_DOMAIN", u32, nv_gpu_info_t, pci_info.domain);
    F("NV_GPU_INFO_PCI_BUS", u8, nv_gpu_info_t, pci_info.bus);
    F("NV_GPU_INFO_PCI_SLOT", u8, nv_gpu_info_t, pci_info.slot);
    F("NV_GPU_INFO_PCI_FUNC", u8, nv_gpu_info_t, pci_info.function);
    F("NV_GPU_INFO_OS_DEV_PTR", ptr, nv_gpu_info_t, os_device_ptr);

    /* nv_file_private_t and nv_event_t */
    S("NVFP_SIZE", nv_file_private_t);
    F("NVFP_EVENT_POSTING_REFCOUNT", i32, nv_file_private_t, event_posting_refcount);
    S("NV_EVENT_SIZE", nv_event_t);
    F("NV_EVENT_NVFP", ptr, nv_event_t, nvfp);
    F("NV_EVENT_HOBJECT", u32, nv_event_t, hObject);
    F("NV_EVENT_INDEX", u32, nv_event_t, index);
    F("NV_EVENT_INFO32", u32, nv_event_t, info32);
    F("NV_EVENT_INFO16", u16, nv_event_t, info16);

    /* os_version_info and nv_parm_t, mirrored by Rust structs in os.rs / params.rs */
    S("OS_VERSION_INFO_SIZE", os_version_info);
    O("OS_VERSION_INFO_MINOR", os_version_info, os_minor_version);
    O("OS_VERSION_INFO_BUILD", os_version_info, os_build_number);
    O("OS_VERSION_INFO_VERSION", os_version_info, os_build_version_str);
    O("OS_VERSION_INFO_DATE", os_version_info, os_build_date_plus_str);
    S("NV_PARM_SIZE", nv_parm_t);
    O("NV_PARM_DATA", nv_parm_t, data);

    /* nv_printf debug levels */
    V("NV_DBG_ERRORS", i32, NV_DBG_ERRORS);

    /* NV_MEMORY_* caching types */
    V("NV_MEMORY_CACHED", u32, NV_MEMORY_CACHED);
    V("NV_MEMORY_UNCACHED", u32, NV_MEMORY_UNCACHED);
    V("NV_MEMORY_WRITECOMBINED", u32, NV_MEMORY_WRITECOMBINED);

    /* /dev/nvidiactl and /dev/nvidia0 ioctls */
    V("NV_ESC_RM_CONTROL", u32, NV_ESC_RM_CONTROL);
    V("NV_ESC_RM_MAP_MEMORY", u32, NV_ESC_RM_MAP_MEMORY);
    V("NV_ESC_CARD_INFO", u32, NV_ESC_CARD_INFO);
    V("NV_ESC_CHECK_VERSION_STR", u32, NV_ESC_CHECK_VERSION_STR);
    V("NV_ESC_IOCTL_XFER_CMD", u32, NV_ESC_IOCTL_XFER_CMD);
    V("NV_ESC_ATTACH_GPUS_TO_FD", u32, NV_ESC_ATTACH_GPUS_TO_FD);
    V("NV_ESC_QUERY_DEVICE_INTR", u32, NV_ESC_QUERY_DEVICE_INTR);
    V("NV_ESC_SYS_PARAMS", u32, NV_ESC_SYS_PARAMS);
    V("NV_ESC_EXPORT_TO_DMABUF_FD", u32, NV_ESC_EXPORT_TO_DMABUF_FD);
    V("NV_ESC_WAIT_OPEN_COMPLETE", u32, NV_ESC_WAIT_OPEN_COMPLETE);
    V("NV_ESC_NUMA_INFO", u32, NV_ESC_NUMA_INFO);
    V("NV_ESC_SET_NUMA_STATUS", u32, NV_ESC_SET_NUMA_STATUS);
    V("NV_ABSOLUTE_MAX_IOCTL_SIZE", usize, NV_ABSOLUTE_MAX_IOCTL_SIZE);

    S("CARD_INFO_SIZE", nv_ioctl_card_info_t);
    F("CARD_INFO_VALID", u8, nv_ioctl_card_info_t, valid);
    O("CARD_INFO_PCI_INFO", nv_ioctl_card_info_t, pci_info);
    F("CARD_INFO_GPU_ID", u32, nv_ioctl_card_info_t, gpu_id);
    F("CARD_INFO_INTERRUPT_LINE", u16, nv_ioctl_card_info_t, interrupt_line);
    F("CARD_INFO_REG_ADDRESS", u64, nv_ioctl_card_info_t, reg_address);
    F("CARD_INFO_REG_SIZE", u64, nv_ioctl_card_info_t, reg_size);
    F("CARD_INFO_FB_ADDRESS", u64, nv_ioctl_card_info_t, fb_address);
    F("CARD_INFO_FB_SIZE", u64, nv_ioctl_card_info_t, fb_size);
    F("CARD_INFO_MINOR_NUMBER", u32, nv_ioctl_card_info_t, minor_number);
    S("RM_API_VERSION_SIZE", nv_ioctl_rm_api_version_t);
    S("XFER_SIZE", nv_ioctl_xfer_t);
    F("XFER_CMD", u32, nv_ioctl_xfer_t, cmd);
    F("XFER_LEN", u32, nv_ioctl_xfer_t, size);
    F("XFER_PTR", u64, nv_ioctl_xfer_t, ptr);
    S("QUERY_DEVICE_INTR_SIZE", nv_ioctl_query_device_intr_t);
    S("SYS_PARAMS_SIZE", nv_ioctl_sys_params_t);
    S("EXPORT_TO_DMABUF_FD_SIZE", nv_ioctl_export_to_dma_buf_fd_t);
    S("WAIT_OPEN_COMPLETE_SIZE", nv_ioctl_wait_open_complete_t);
    S("NUMA_INFO_SIZE", nv_ioctl_numa_info_t);
    S("SET_NUMA_STATUS_SIZE", nv_ioctl_set_numa_status_t);
    S("ATTACH_GPUS_ENTRY_SIZE", NvU32);

    probe_rmapi(); /* NV_ESC_RM_CONTROL parameters: probe/rmapi.c */

    /* /dev/nvidia-uvm */
    V("UVM_INITIALIZE", u32, UVM_INITIALIZE);
    V("UVM_DEINITIALIZE", u32, UVM_DEINITIALIZE);
    F("UVM_INITIALIZE_RM_STATUS", u32, UVM_INITIALIZE_PARAMS, rmStatus);

    /* nv_alloc_mapping_list_node_t (mmap context) */
    F("MAPPING_NODE_PRANGES", ptr, nv_alloc_mapping_list_node_t, context.memArea.pRanges);
    F("MAPPING_NODE_NUM_RANGES", u64, nv_alloc_mapping_list_node_t, context.memArea.numRanges);
    F("MAPPING_NODE_ALLOC", ptr, nv_alloc_mapping_list_node_t, context.alloc);
    F("MAPPING_NODE_PAGE_INDEX", u64, nv_alloc_mapping_list_node_t, context.page_index);
    F("MAPPING_NODE_VALID", u8, nv_alloc_mapping_list_node_t, context.valid);
    F("MAPPING_NODE_CACHING", u32, nv_alloc_mapping_list_node_t, context.caching);
    F("MAPPING_NODE_NEXT", ptr, nv_alloc_mapping_list_node_t, pNext);
    S("MEMORY_RANGE_SIZE", MemoryRange);
    F("MEMORY_RANGE_START", u64, MemoryRange, start);
    F("MEMORY_RANGE_LEN", u64, MemoryRange, size);

    /* /dev/nvidia-modeset */
    V("NVKMS_CLIENT_USER_SPACE", u32, NVKMS_CLIENT_USER_SPACE);
    V("NVKMS_CLIENT_KERNEL_SPACE", u32, NVKMS_CLIENT_KERNEL_SPACE);
    V("NVKMS_IOCTL_IOWR", u32, NVKMS_IOCTL_IOWR);

    /* NvKmsKapiFunctionsTable */
    S("NVKMS_KAPI_FUNCS_SIZE", struct NvKmsKapiFunctionsTable);
#define FN(name, m) F(name, ptr, struct NvKmsKapiFunctionsTable, m)
    FN("NVKMS_KAPI_FN_VERSION", versionString);
    FN("NVKMS_KAPI_FN_ALLOC_DEV", allocateDevice);
    FN("NVKMS_KAPI_FN_FREE_DEV", freeDevice);
    FN("NVKMS_KAPI_FN_GRAB_OWNERSHIP", grabOwnership);
    FN("NVKMS_KAPI_FN_RELEASE_OWNERSHIP", releaseOwnership);
    FN("NVKMS_KAPI_FN_GRANT_PERMS", grantPermissions);
    FN("NVKMS_KAPI_FN_REVOKE_PERMS", revokePermissions);
    FN("NVKMS_KAPI_FN_GRANT_SUB_OWNER", grantSubOwnership);
    FN("NVKMS_KAPI_FN_REVOKE_SUB_OWNER", revokeSubOwnership);
    FN("NVKMS_KAPI_FN_DECLARE_EVENT", declareEventInterest);
    FN("NVKMS_KAPI_FN_GET_DEV_RES", getDeviceResourcesInfo);
    FN("NVKMS_KAPI_FN_GET_DISPLAYS", getDisplays);
    FN("NVKMS_KAPI_FN_GET_CONN_INFO", getConnectorInfo);
    FN("NVKMS_KAPI_FN_GET_STATIC_DPY", getStaticDisplayInfo);
    FN("NVKMS_KAPI_FN_GET_DYN_DPY", getDynamicDisplayInfo);
    FN("NVKMS_KAPI_FN_ALLOC_MEM", allocateMemory);
    FN("NVKMS_KAPI_FN_IMPORT_MEM", importMemory);
    FN("NVKMS_KAPI_FN_EXPORT_MEM", exportMemory);
    FN("NVKMS_KAPI_FN_FREE_MEM", freeMemory);
    FN("NVKMS_KAPI_FN_MAP_MEM", mapMemory);
    FN("NVKMS_KAPI_FN_UNMAP_MEM", unmapMemory);
    FN("NVKMS_KAPI_FN_IS_VIDMEM", isVidmem);
    FN("NVKMS_KAPI_FN_GC6_INC", gc6BlockerRefCntInc);
    FN("NVKMS_KAPI_FN_GC6_DEC", gc6BlockerRefCntDec);
    FN("NVKMS_KAPI_FN_CREATE_SURF", createSurface);
    FN("NVKMS_KAPI_FN_DESTROY_SURF", destroySurface);
    FN("NVKMS_KAPI_FN_GET_DPY_MODE", getDisplayMode);
    FN("NVKMS_KAPI_FN_APPLY_MODESET", applyModeSetConfig);
    FN("NVKMS_KAPI_FN_GET_MEM_PAGES", getMemoryPages);
    FN("NVKMS_KAPI_FN_FREE_MEM_PAGES", freeMemoryPages);
    FN("NVKMS_KAPI_FN_IMPORT_SEMSURF", importSemaphoreSurface);
    FN("NVKMS_KAPI_FN_FREE_SEMSURF", freeSemaphoreSurface);
    FN("NVKMS_KAPI_FN_REG_SEM_CB", registerSemaphoreSurfaceCallback);
    FN("NVKMS_KAPI_FN_UNREG_SEM_CB", unregisterSemaphoreSurfaceCallback);
    FN("NVKMS_KAPI_FN_FB_DISABLED", framebufferConsoleDisabled);
#undef FN

    /* KAPI limits and enums */
    V("NVKMS_KAPI_MAX_HEADS", usize, NVKMS_KAPI_MAX_HEADS);
    V("NVKMS_KAPI_MAX_CLONE_DISPLAYS", usize, NVKMS_KAPI_MAX_CLONE_DISPLAYS);
    V("NVKMS_KAPI_REG_WAITER_SUCCESS", u32, NVKMS_KAPI_REG_WAITER_SUCCESS);
    V("NVKMS_KAPI_REG_WAITER_ALREADY_SIGNALLED", u32, NVKMS_KAPI_REG_WAITER_ALREADY_SIGNALLED);
    V("NVKMS_EVENT_TYPE_DPY_CHANGED", u32, NVKMS_EVENT_TYPE_DPY_CHANGED);
    V("NVKMS_EVENT_TYPE_DYNAMIC_DPY_CONNECTED", u32, NVKMS_EVENT_TYPE_DYNAMIC_DPY_CONNECTED);
    V("NVKMS_EVENT_TYPE_FLIP_OCCURRED", u32, NVKMS_EVENT_TYPE_FLIP_OCCURRED);
    V("NVKMS_CONNECTOR_TYPE_DP", u32, NVKMS_CONNECTOR_TYPE_DP);
    V("NVKMS_CONNECTOR_TYPE_VGA", u32, NVKMS_CONNECTOR_TYPE_VGA);
    V("NVKMS_CONNECTOR_TYPE_DVI_I", u32, NVKMS_CONNECTOR_TYPE_DVI_I);
    V("NVKMS_CONNECTOR_TYPE_DVI_D", u32, NVKMS_CONNECTOR_TYPE_DVI_D);
    V("NVKMS_CONNECTOR_TYPE_LVDS", u32, NVKMS_CONNECTOR_TYPE_LVDS);
    V("NVKMS_CONNECTOR_TYPE_USBC", u32, NVKMS_CONNECTOR_TYPE_USBC);
    V("NVKMS_FORMAT_A8R8G8B8", u32, NvKmsSurfaceMemoryFormatA8R8G8B8);
    V("NVKMS_FORMAT_X8R8G8B8", u32, NvKmsSurfaceMemoryFormatX8R8G8B8);
    V("NVKMS_FORMAT_A2B10G10R10", u32, NvKmsSurfaceMemoryFormatA2B10G10R10);
    V("NVKMS_FORMAT_X2B10G10R10", u32, NvKmsSurfaceMemoryFormatX2B10G10R10);
    V("NVKMS_FORMAT_A8B8G8R8", u32, NvKmsSurfaceMemoryFormatA8B8G8R8);
    V("NVKMS_FORMAT_X8B8G8R8", u32, NvKmsSurfaceMemoryFormatX8B8G8R8);
    V("NVKMS_LAYOUT_BLOCK_LINEAR", u32, NvKmsSurfaceMemoryLayoutBlockLinear);
    V("NVKMS_LAYOUT_PITCH", u32, NvKmsSurfaceMemoryLayoutPitch);
    V("NVKMS_KAPI_MAPPING_TYPE_USER", u32, NVKMS_KAPI_MAPPING_TYPE_USER);
    V("NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT", u32, NVKMS_KAPI_ALLOCATION_TYPE_SCANOUT);
    V("NVKMS_KAPI_ALLOCATION_TYPE_OFFSCREEN", u32, NVKMS_KAPI_ALLOCATION_TYPE_OFFSCREEN);
    V("NVKMS_OLUT_FP_NORM_SCALE_DEFAULT", u32, NVKMS_OLUT_FP_NORM_SCALE_DEFAULT);
    V("NV_KMS_REQUESTED_COLOR_FORMAT_UNKNOWN", u32, NV_KMS_DPY_ATTRIBUTE_REQUESTED_COLOR_FORMAT_UNKNOWN);

    /* KAPI parameter structs */
    S("NVKMS_ALLOC_DEV_SIZE", struct NvKmsKapiAllocateDeviceParams);
    F("NVKMS_ALLOC_DEV_GPU_ID", u32, struct NvKmsKapiAllocateDeviceParams, gpuId);
    F("NVKMS_ALLOC_DEV_CB", ptr, struct NvKmsKapiAllocateDeviceParams, eventCallback);

    S("NVKMS_DEV_RES_SIZE", struct NvKmsKapiDeviceResourcesInfo);
    F("NVKMS_DEV_RES_NUM_HEADS", u32, struct NvKmsKapiDeviceResourcesInfo, numHeads);
    F("NVKMS_DEV_RES_SEMSURF_STRIDE", u64, struct NvKmsKapiDeviceResourcesInfo, caps.semsurf.stride);
    F("NVKMS_DEV_RES_MIN_W", u32, struct NvKmsKapiDeviceResourcesInfo, caps.minWidthInPixels);
    F("NVKMS_DEV_RES_MAX_W", u32, struct NvKmsKapiDeviceResourcesInfo, caps.maxWidthInPixels);
    F("NVKMS_DEV_RES_MIN_H", u32, struct NvKmsKapiDeviceResourcesInfo, caps.minHeightInPixels);
    F("NVKMS_DEV_RES_MAX_H", u32, struct NvKmsKapiDeviceResourcesInfo, caps.maxHeightInPixels);
    F("NVKMS_DEV_RES_PITCH_ALIGN", u32, struct NvKmsKapiDeviceResourcesInfo, caps.pitchAlignment);
    F("NVKMS_DEV_RES_HAS_VIDMEM", u32, struct NvKmsKapiDeviceResourcesInfo, caps.hasVideoMemory);
    F("NVKMS_DEV_RES_NUM_DISP_SEMS", u32, struct NvKmsKapiDeviceResourcesInfo, caps.numDisplaySemaphores);
    F("NVKMS_DEV_RES_PAGE_KIND", u8, struct NvKmsKapiDeviceResourcesInfo, caps.genericPageKind);

    S("NVKMS_CONN_INFO_SIZE", struct NvKmsKapiConnectorInfo);
    F("NVKMS_CONN_INFO_TYPE", u32, struct NvKmsKapiConnectorInfo, type);
    S("NVKMS_STATIC_DPY_SIZE", struct NvKmsKapiStaticDisplayInfo);
    F("NVKMS_STATIC_DPY_CONN", u32, struct NvKmsKapiStaticDisplayInfo, connectorHandle);
    F("NVKMS_STATIC_DPY_HEADMASK", u32, struct NvKmsKapiStaticDisplayInfo, headMask);
    S("NVKMS_DYN_DPY_SIZE", struct NvKmsKapiDynamicDisplayParams);
    F("NVKMS_DYN_DPY_HANDLE", u32, struct NvKmsKapiDynamicDisplayParams, handle);
    F("NVKMS_DYN_DPY_CONNECTED", u32, struct NvKmsKapiDynamicDisplayParams, connected);
    F("NVKMS_DYN_DPY_EDID_SIZE", u16, struct NvKmsKapiDynamicDisplayParams, edid.bufferSize);
    O("NVKMS_DYN_DPY_EDID_BUF", struct NvKmsKapiDynamicDisplayParams, edid.buffer);
    L("NVKMS_DYN_DPY_EDID_BUF_LEN", struct NvKmsKapiDynamicDisplayParams, edid.buffer);

    S("NVKMS_DPY_MODE_SIZE", KapiMode);
    F("NVKMS_DPY_MODE_REFRESH", u32, KapiMode, timings.refreshRate);
    F("NVKMS_DPY_MODE_PCLK", u32, KapiMode, timings.pixelClockHz);
    F("NVKMS_DPY_MODE_HVIS", u32, KapiMode, timings.hVisible);
    F("NVKMS_DPY_MODE_HSYNC_S", u32, KapiMode, timings.hSyncStart);
    F("NVKMS_DPY_MODE_HSYNC_E", u32, KapiMode, timings.hSyncEnd);
    F("NVKMS_DPY_MODE_HTOTAL", u32, KapiMode, timings.hTotal);
    F("NVKMS_DPY_MODE_HSKEW", u32, KapiMode, timings.hSkew);
    F("NVKMS_DPY_MODE_VVIS", u32, KapiMode, timings.vVisible);
    F("NVKMS_DPY_MODE_VSYNC_S", u32, KapiMode, timings.vSyncStart);
    F("NVKMS_DPY_MODE_VSYNC_E", u32, KapiMode, timings.vSyncEnd);
    F("NVKMS_DPY_MODE_VTOTAL", u32, KapiMode, timings.vTotal);
    F("NVKMS_DPY_MODE_FLAGS", u32, KapiMode, timings.flags);
    F("NVKMS_DPY_MODE_WIDTH_MM", u32, KapiMode, timings.widthMM);
    F("NVKMS_DPY_MODE_HEIGHT_MM", u32, KapiMode, timings.heightMM);
    FLAG("NVKMS_MODE_FLAG_INTERLACED", u32, KapiMode, timings.flags, interlaced);
    FLAG("NVKMS_MODE_FLAG_DOUBLE_SCAN", u32, KapiMode, timings.flags, doubleScan);
    FLAG("NVKMS_MODE_FLAG_HSYNC_POS", u32, KapiMode, timings.flags, hSyncPos);
    FLAG("NVKMS_MODE_FLAG_HSYNC_NEG", u32, KapiMode, timings.flags, hSyncNeg);
    FLAG("NVKMS_MODE_FLAG_VSYNC_POS", u32, KapiMode, timings.flags, vSyncPos);
    FLAG("NVKMS_MODE_FLAG_VSYNC_NEG", u32, KapiMode, timings.flags, vSyncNeg);

    S("NVKMS_ALLOC_MEM_SIZE", struct NvKmsKapiAllocateMemoryParams);
    F("NVKMS_ALLOC_MEM_LAYOUT", u32, struct NvKmsKapiAllocateMemoryParams, layout);
    F("NVKMS_ALLOC_MEM_TYPE", u32, struct NvKmsKapiAllocateMemoryParams, type);
    F("NVKMS_ALLOC_MEM_BYTES", u64, struct NvKmsKapiAllocateMemoryParams, size);
    F("NVKMS_ALLOC_MEM_NO_CACHE", u8, struct NvKmsKapiAllocateMemoryParams, noDisplayCaching);
    F("NVKMS_ALLOC_MEM_VIDMEM", u8, struct NvKmsKapiAllocateMemoryParams, useVideoMemory);
    F("NVKMS_ALLOC_MEM_COMPR", ptr, struct NvKmsKapiAllocateMemoryParams, compressible);

    S("NVKMS_CREATE_SURF_SIZE", KapiCreateSurf);
    F("NVKMS_CREATE_SURF_PLANE0_MEM", ptr, KapiCreateSurf, planes[0].memory);
    F("NVKMS_CREATE_SURF_PLANE0_OFFSET", u32, KapiCreateSurf, planes[0].offset);
    F("NVKMS_CREATE_SURF_PLANE0_PITCH", u32, KapiCreateSurf, planes[0].pitch);
    F("NVKMS_CREATE_SURF_W", u32, KapiCreateSurf, width);
    F("NVKMS_CREATE_SURF_H", u32, KapiCreateSurf, height);
    F("NVKMS_CREATE_SURF_FMT", u32, KapiCreateSurf, format);
    F("NVKMS_CREATE_SURF_EXPLICIT", u8, KapiCreateSurf, explicit_layout);
    F("NVKMS_CREATE_SURF_LAYOUT", u32, KapiCreateSurf, layout);
    F("NVKMS_CREATE_SURF_LOG2Y", u8, KapiCreateSurf, log2GobsPerBlockY);

    S("NVKMS_REQ_CFG_SIZE", struct NvKmsKapiRequestedModeSetConfig);
    F("NVKMS_REQ_CFG_HEADS_MASK", u32, struct NvKmsKapiRequestedModeSetConfig, headsMask);
    O("NVKMS_REQ_CFG_HEADS", struct NvKmsKapiRequestedModeSetConfig, headRequestedConfig);
    S("NVKMS_REPLY_CFG_SIZE", struct NvKmsKapiModeSetReplyConfig);
    F("NVKMS_REPLY_FLIP_RESULT", u32, struct NvKmsKapiModeSetReplyConfig, flipResult);
    V("NV_KMS_FLIP_RESULT_IN_PROGRESS", u32, NV_KMS_FLIP_RESULT_IN_PROGRESS);

    /* Offsets below are relative to one headRequestedConfig[] entry. */
    S("NVKMS_HEAD_CFG_SIZE", KapiHeadCfg);
    F("NVKMS_HEAD_CFG_FLAGS", u16, KapiHeadCfg, flags);
    FLAG("NVKMS_HEAD_FLAG_ACTIVE_CHANGED", u16, KapiHeadCfg, flags, activeChanged);
    FLAG("NVKMS_HEAD_FLAG_DISPLAYS_CHANGED", u16, KapiHeadCfg, flags, displaysChanged);
    FLAG("NVKMS_HEAD_FLAG_MODE_CHANGED", u16, KapiHeadCfg, flags, modeChanged);
    F("NVKMS_HEAD_ACTIVE", u8, KapiHeadCfg, modeSetConfig.bActive);
    F("NVKMS_HEAD_NUM_DPY", u32, KapiHeadCfg, modeSetConfig.numDisplays);
    F("NVKMS_HEAD_DPY0", u32, KapiHeadCfg, modeSetConfig.displays[0]);
    O("NVKMS_HEAD_MODE", KapiHeadCfg, modeSetConfig.mode);
    F("NVKMS_HEAD_OLUT_SCALE", u32, KapiHeadCfg, modeSetConfig.olutFpNormScale);
    F("NVKMS_HEAD_COLOR_FMT", u32, KapiHeadCfg, modeSetConfig.colorFormat);

    /* Offsets below are relative to headRequestedConfig[].layerRequestedConfig[0]. */
    O("NVKMS_HEAD_LAYER0", KapiHeadCfg, layerRequestedConfig[0]);
    F("NVKMS_LAYER_SURFACE", ptr, KapiLayerCfg, config.surface);
    F("NVKMS_LAYER_MIN_PRESENT", u8, KapiLayerCfg, config.minPresentInterval);
    F("NVKMS_LAYER_TEARING", u8, KapiLayerCfg, config.tearing);
    F("NVKMS_LAYER_SRCX", u16, KapiLayerCfg, config.srcX);
    F("NVKMS_LAYER_SRCY", u16, KapiLayerCfg, config.srcY);
    F("NVKMS_LAYER_SRCW", u16, KapiLayerCfg, config.srcWidth);
    F("NVKMS_LAYER_SRCH", u16, KapiLayerCfg, config.srcHeight);
    F("NVKMS_LAYER_DSTX", i16, KapiLayerCfg, config.dstX);
    F("NVKMS_LAYER_DSTY", i16, KapiLayerCfg, config.dstY);
    F("NVKMS_LAYER_DSTW", u16, KapiLayerCfg, config.dstWidth);
    F("NVKMS_LAYER_DSTH", u16, KapiLayerCfg, config.dstHeight);
    F("NVKMS_LAYER_CSC_M00", i32, KapiLayerCfg, config.csc.m[0][0]);
    F("NVKMS_LAYER_CSC_M11", i32, KapiLayerCfg, config.csc.m[1][1]);
    F("NVKMS_LAYER_CSC_M22", i32, KapiLayerCfg, config.csc.m[2][2]);
    F("NVKMS_LAYER_FLAGS", u16, KapiLayerCfg, flags);
    FLAG("NVKMS_LAYER_FLAG_SURFACE_CHANGED", u16, KapiLayerCfg, flags, surfaceChanged);
    FLAG("NVKMS_LAYER_FLAG_SRC_XY_CHANGED", u16, KapiLayerCfg, flags, srcXYChanged);
    FLAG("NVKMS_LAYER_FLAG_SRC_WH_CHANGED", u16, KapiLayerCfg, flags, srcWHChanged);
    FLAG("NVKMS_LAYER_FLAG_DST_XY_CHANGED", u16, KapiLayerCfg, flags, dstXYChanged);
    FLAG("NVKMS_LAYER_FLAG_DST_WH_CHANGED", u16, KapiLayerCfg, flags, dstWHChanged);

    F("NVKMS_EVENT_TYPE", u32, struct NvKmsKapiEvent, type);
    F("NVKMS_EVENT_FLIP_HEAD", u32, struct NvKmsKapiEvent, u.flipOccurred.head);

    /* nvidia-drm private ioctls (nv_drm_common_ioctl.h); nr = DRM_COMMAND_BASE (0x40) + cmd */
#define DRM(name) V("DRM_NVIDIA_" #name, u32, 0x40 + DRM_NVIDIA_##name)
    DRM(GEM_IMPORT_NVKMS_MEMORY);
    DRM(GEM_IMPORT_USERSPACE_MEMORY);
    DRM(GET_DEV_INFO);
    DRM(FENCE_SUPPORTED);
    DRM(GET_CLIENT_CAPABILITY);
    DRM(GEM_EXPORT_NVKMS_MEMORY);
    DRM(GEM_MAP_OFFSET);
    DRM(GEM_ALLOC_NVKMS_MEMORY);
    DRM(GEM_EXPORT_DMABUF_MEMORY);
    DRM(GEM_IDENTIFY_OBJECT);
    DRM(DMABUF_SUPPORTED);
    DRM(GET_DPY_ID_FOR_CONNECTOR_ID);
    DRM(GET_CONNECTOR_ID_FOR_DPY_ID);
    DRM(GRANT_PERMISSIONS);
    DRM(REVOKE_PERMISSIONS);
    DRM(SEMSURF_FENCE_CTX_CREATE);
    DRM(SEMSURF_FENCE_CREATE);
    DRM(SEMSURF_FENCE_WAIT);
    DRM(SEMSURF_FENCE_ATTACH);
    DRM(GET_DRM_FILE_UNIQUE_ID);
    DRM(SEMSURF_EXPORT_TO_SYNCOBJ_POINT);
    DRM(SYNCOBJ_GET_SYNCFD);
#undef DRM
    V("NV_GEM_ALLOC_NO_SCANOUT", u32, NV_GEM_ALLOC_NO_SCANOUT);
    V("NV_GEM_OBJECT_NVKMS", u32, NV_GEM_OBJECT_NVKMS);
    V("NV_GEM_OBJECT_DMABUF", u32, NV_GEM_OBJECT_DMABUF);
    V("NV_GEM_OBJECT_USERMEMORY", u32, NV_GEM_OBJECT_USERMEMORY);
    V("NV_GEM_OBJECT_UNKNOWN", u32, NV_GEM_OBJECT_UNKNOWN);
    V("NV_DRM_PERMISSIONS_TYPE_MODESET", u32, NV_DRM_PERMISSIONS_TYPE_MODESET);
    V("NV_DRM_PERMISSIONS_TYPE_SUB_OWNER", u32, NV_DRM_PERMISSIONS_TYPE_SUB_OWNER);

#define P(name, ty, T, m) F(name, ty, struct drm_nvidia_##T##_params, m)
    P("GEM_IMPORT_NVKMS_MEM_SIZE", u64, gem_import_nvkms_memory, mem_size);
    P("GEM_IMPORT_NVKMS_PARAMS_PTR", u64, gem_import_nvkms_memory, nvkms_params_ptr);
    P("GEM_IMPORT_NVKMS_PARAMS_SIZE", u64, gem_import_nvkms_memory, nvkms_params_size);
    P("GEM_IMPORT_NVKMS_HANDLE", u32, gem_import_nvkms_memory, handle);
    P("GEM_IMPORT_USER_SIZE", u64, gem_import_userspace_memory, size);
    P("GEM_IMPORT_USER_ADDRESS", u64, gem_import_userspace_memory, address);
    P("GEM_IMPORT_USER_HANDLE", u32, gem_import_userspace_memory, handle);
    P("DEV_INFO_GPU_ID", u32, get_dev_info, gpu_id);
    P("DEV_INFO_MIG_DEVICE", u32, get_dev_info, mig_device);
    P("DEV_INFO_PRIMARY_INDEX", u32, get_dev_info, primary_index);
    P("DEV_INFO_SUPPORTS_ALLOC", u32, get_dev_info, supports_alloc);
    P("DEV_INFO_GENERIC_PAGE_KIND", u32, get_dev_info, generic_page_kind);
    P("DEV_INFO_PAGE_KIND_GENERATION", u32, get_dev_info, page_kind_generation);
    P("DEV_INFO_SECTOR_LAYOUT", u32, get_dev_info, sector_layout);
    P("DEV_INFO_SUPPORTS_SYNC_FD", u32, get_dev_info, supports_sync_fd);
    P("DEV_INFO_SUPPORTS_SEMSURF", u32, get_dev_info, supports_semsurf);
    P("CLIENT_CAP_CAPABILITY", u64, get_client_capability, capability);
    P("CLIENT_CAP_VALUE", u64, get_client_capability, value);
    P("GEM_EXPORT_NVKMS_HANDLE", u32, gem_export_nvkms_memory, handle);
    P("GEM_EXPORT_NVKMS_PAD", u32, gem_export_nvkms_memory, __pad);
    P("GEM_EXPORT_NVKMS_PARAMS_PTR", u64, gem_export_nvkms_memory, nvkms_params_ptr);
    P("GEM_EXPORT_NVKMS_PARAMS_SIZE", u64, gem_export_nvkms_memory, nvkms_params_size);
    P("GEM_EXPORT_DMABUF_HANDLE", u32, gem_export_dmabuf_memory, handle);
    P("GEM_EXPORT_DMABUF_PAD", u32, gem_export_dmabuf_memory, __pad);
    P("GEM_EXPORT_DMABUF_PARAMS_PTR", u64, gem_export_dmabuf_memory, nvkms_params_ptr);
    P("GEM_EXPORT_DMABUF_PARAMS_SIZE", u64, gem_export_dmabuf_memory, nvkms_params_size);
    P("GEM_MAP_OFFSET_HANDLE", u32, gem_map_offset, handle);
    P("GEM_MAP_OFFSET_PAD", u32, gem_map_offset, __pad);
    P("GEM_MAP_OFFSET_OFFSET", u64, gem_map_offset, offset);
    P("GEM_ALLOC_HANDLE", u32, gem_alloc_nvkms_memory, handle);
    P("GEM_ALLOC_BLOCK_LINEAR", u8, gem_alloc_nvkms_memory, block_linear);
    P("GEM_ALLOC_COMPRESSIBLE", u8, gem_alloc_nvkms_memory, compressible);
    P("GEM_ALLOC_PAD0", u16, gem_alloc_nvkms_memory, __pad0);
    P("GEM_ALLOC_MEMORY_SIZE", u64, gem_alloc_nvkms_memory, memory_size);
    P("GEM_ALLOC_FLAGS", u32, gem_alloc_nvkms_memory, flags);
    P("GEM_ALLOC_PAD1", u32, gem_alloc_nvkms_memory, __pad1);
    P("GEM_IDENTIFY_HANDLE", u32, gem_identify_object, handle);
    P("GEM_IDENTIFY_OBJECT_TYPE", u32, gem_identify_object, object_type);
    P("DPY_FOR_CONN_CONNECTOR_ID", u32, get_dpy_id_for_connector_id, connectorId);
    P("DPY_FOR_CONN_DPY_ID", u32, get_dpy_id_for_connector_id, dpyId);
    P("CONN_FOR_DPY_DPY_ID", u32, get_connector_id_for_dpy_id, dpyId);
    P("CONN_FOR_DPY_CONNECTOR_ID", u32, get_connector_id_for_dpy_id, connectorId);
    P("GRANT_PERMS_FD", i32, grant_permissions, fd);
    P("GRANT_PERMS_DPY_ID", u32, grant_permissions, dpyId);
    P("GRANT_PERMS_TYPE", u32, grant_permissions, type);
    P("REVOKE_PERMS_DPY_ID", u32, revoke_permissions, dpyId);
    P("REVOKE_PERMS_TYPE", u32, revoke_permissions, type);
    P("SEMSURF_CTX_INDEX", u64, semsurf_fence_ctx_create, index);
    P("SEMSURF_CTX_PARAMS_PTR", u64, semsurf_fence_ctx_create, nvkms_params_ptr);
    P("SEMSURF_CTX_PARAMS_SIZE", u64, semsurf_fence_ctx_create, nvkms_params_size);
    P("SEMSURF_CTX_HANDLE", u32, semsurf_fence_ctx_create, handle);
    P("SEMSURF_CREATE_CTX_HANDLE", u32, semsurf_fence_create, fence_context_handle);
    P("SEMSURF_CREATE_WAIT_VALUE", u64, semsurf_fence_create, wait_value);
    P("SEMSURF_CREATE_FD", i32, semsurf_fence_create, fd);
    P("SEMSURF_WAIT_CTX_HANDLE", u32, semsurf_fence_wait, fence_context_handle);
    P("SEMSURF_WAIT_FD", i32, semsurf_fence_wait, fd);
    P("SEMSURF_WAIT_PRE_VALUE", u64, semsurf_fence_wait, pre_wait_value);
    P("SEMSURF_WAIT_POST_VALUE", u64, semsurf_fence_wait, post_wait_value);
    P("SEMSURF_ATTACH_HANDLE", u32, semsurf_fence_attach, handle);
    P("SEMSURF_ATTACH_CTX_HANDLE", u32, semsurf_fence_attach, fence_context_handle);
    P("SEMSURF_ATTACH_WAIT_VALUE", u64, semsurf_fence_attach, wait_value);
    P("FILE_UNIQUE_ID", u64, get_drm_file_unique_id, id);
    P("SEMSURF_EXPORT_CTX_HANDLE", u32, semsurf_export_to_syncobj_point, fence_context_handle);
    P("SEMSURF_EXPORT_SYNCOBJ", u32, semsurf_export_to_syncobj_point, syncobj_handle);
    P("SEMSURF_EXPORT_WAIT_VALUE", u64, semsurf_export_to_syncobj_point, wait_value);
    P("SEMSURF_EXPORT_POINT", u64, semsurf_export_to_syncobj_point, syncobj_point);
    P("SYNCOBJ_SYNCFD_HANDLE", u32, syncobj_get_syncfd, syncobj_handle);
    P("SYNCOBJ_SYNCFD_FD", i32, syncobj_get_syncfd, fd);
    P("SYNCOBJ_SYNCFD_POINT", u64, syncobj_get_syncfd, syncobj_point);
#undef P
    return 0;
}
