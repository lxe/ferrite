/*
 * Stand-in for <drm/drm.h>, which nv_drm_common_ioctl.h includes. layout.c
 * reads only that header's struct definitions and command numbers; it never
 * expands the DRM_IO* macros, so it needs nothing from the real header and
 * the probe does not depend on the build host's Linux UAPI headers.
 */
#include <stdint.h>
typedef uint8_t __u8;
typedef uint16_t __u16;
typedef uint32_t __u32;
typedef uint64_t __u64;
typedef int32_t __s32;
typedef int64_t __s64;
