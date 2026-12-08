/* Experimental CANexus native ABI proof, NOT a stable public SDK.
 * All functions use the C calling convention and return 0 on success,
 * nonzero plugin-defined status otherwise (except abi_version).
 * Host buffers are valid only for the duration of a call; never retain them.
 * No host callbacks, allocator sharing, threads after teardown, or unwinding.
 */
#ifndef CANEXUS_PLUGIN_ABI_V1_H
#define CANEXUS_PLUGIN_ABI_V1_H

#include <stdint.h>

#if defined(_WIN32)
#define CX_PLUGIN_EXPORT __declspec(dllexport)
#else
#define CX_PLUGIN_EXPORT __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

CX_PLUGIN_EXPORT uint32_t cx_plugin_abi_version(void);
CX_PLUGIN_EXPORT uint32_t cx_plugin_descriptor(uint8_t *reply, uint32_t capacity,
                                               uint32_t *written);
CX_PLUGIN_EXPORT uint32_t cx_plugin_create(uint64_t *handle);
CX_PLUGIN_EXPORT uint32_t cx_plugin_invoke(uint64_t handle,
                                          const uint8_t *action, uint32_t action_len,
                                          const uint8_t *request, uint32_t request_len,
                                          uint8_t *reply, uint32_t capacity,
                                          uint32_t *written);
CX_PLUGIN_EXPORT uint32_t cx_plugin_destroy(uint64_t handle);

#ifdef __cplusplus
}
#endif

#endif
