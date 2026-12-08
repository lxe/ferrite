/*
 * Second translation unit of the NVIDIA ABI probe (see ../layout.c): the RM
 * control API structs from NVIDIA's SDK headers. Those headers carry their own
 * copy of rs_access.h, which cannot share a translation unit with the
 * kernel-interface copy that nv.h includes, so they are probed here, with only
 * the SDK include directory on the path.
 */
#include "probe.h"
#include "nvos.h"
#include "ctrl/ctrlcb33.h"

void probe_rmapi(void)
{
    /* NV_ESC_RM_CONTROL parameters (NVOS54) and the one control Ferrite answers itself */
    S("NVOS54_SIZE", NVOS54_PARAMETERS);
    F("NVOS54_CMD", u32, NVOS54_PARAMETERS, cmd);
    F("NVOS54_PARAMS", u64, NVOS54_PARAMETERS, params);
    F("NVOS54_PARAMS_SIZE", u32, NVOS54_PARAMETERS, paramsSize);
    F("NVOS54_STATUS", u32, NVOS54_PARAMETERS, status);
    V("NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES", u32, NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES);
    S("NV_CONF_COMPUTE_GET_CAPABILITIES_PARAMS_SIZE", NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES_PARAMS);
}
