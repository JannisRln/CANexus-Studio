/* Experimental ABI 2: read-only native capture, not a stable SDK.
 * Inherits all ABI 1 functions; cx_plugin_abi_version returns 2.
 * For receive_capture=true, cx_plugin_capture is required. The pointer
 * is read-only and valid only during the call. Return 0 on success.
 * All wire fields are explicitly little endian; do not cast to C structs.
 * Full offsets and limits: docs/development/plugin-native-capture.md.
 */
#ifndef CANEXUS_PLUGIN_ABI_V2_H
#define CANEXUS_PLUGIN_ABI_V2_H
#include "canexus_plugin_abi_v1.h"
#define CX_CAPTURE_MAX_BYTES 1048576u
#define CX_CAPTURE_MAX_EVENTS 256u
#define CX_CAPTURE_HEADER_BYTES 120u
#define CX_CAPTURE_RECORD_BYTES 60u
#define CX_CAPTURE_CAN 1u
#define CX_CAPTURE_ETHERNET 2u
#ifdef __cplusplus
extern "C" {
#endif
CX_PLUGIN_EXPORT uint32_t cx_plugin_capture(uint64_t handle,
                                            const uint8_t *bytes,
                                            uint32_t length);
#ifdef __cplusplus
}
#endif
#endif
