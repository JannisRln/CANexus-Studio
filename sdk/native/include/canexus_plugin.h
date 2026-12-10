#ifndef CANEXUS_PLUGIN_H
#define CANEXUS_PLUGIN_H
#include <stdint.h>

#if defined(_WIN32)
#define CX_EXPORT __declspec(dllexport)
#define CX_CALL __cdecl
#else
#define CX_EXPORT __attribute__((visibility("default")))
#define CX_CALL
#endif
#ifdef __cplusplus
extern "C" {
#endif

/** Experimental ABI revisions, not a stable SDK compatibility promise. */
#define CX_ABI_COMMAND 1u
#define CX_ABI_CAPTURE 2u
#define CX_HOST_CONTRACT 2u
#define CX_MAX_ACTION_BYTES 65536u
#define CX_CAPTURE_HEADER_BYTES 120u
#define CX_CAPTURE_RECORD_BYTES 60u
#define CX_CAPTURE_MAX_BYTES 1048576u
#define CX_CAPTURE_MAX_EVENTS 256u

/** Zero is success. Nonzero codes are plugin-local diagnostics, not host grants. */
typedef uint32_t cx_status;
typedef uint64_t cx_instance;
#define CX_OK 0u
#define CX_ERR_ARGUMENT 1u
#define CX_ERR_BUFFER 2u
#define CX_ERR_HANDLE 3u
#define CX_ERR_ACTION 4u
#define CX_ERR_LIMIT 5u

/** Return exactly one supported revision. ABI 2 is required for capture. */
CX_EXPORT uint32_t CX_CALL cx_plugin_abi_version(void);
/** Write the canonical manifest descriptor into caller-owned storage. */
CX_EXPORT cx_status CX_CALL cx_plugin_descriptor(uint8_t *out, uint32_t capacity,
                                                  uint32_t *written);
/** Create independent plugin-local state and return a nonzero opaque handle. */
CX_EXPORT cx_status CX_CALL cx_plugin_create(cx_instance *out);
/** Invoke a declared command; inputs are borrowed, output is caller-owned.
 * No pointer may be retained, and no exceptions may cross this boundary.
 */
#ifndef CX_OMIT_INVOKE
CX_EXPORT cx_status CX_CALL cx_plugin_invoke(cx_instance instance,
    const uint8_t *action, uint32_t action_len, const uint8_t *request,
    uint32_t request_len, uint8_t *reply, uint32_t capacity, uint32_t *written);
#endif
/** Release exactly the specified instance, including after trust revocation. */
CX_EXPORT cx_status CX_CALL cx_plugin_destroy(cx_instance instance);
/** Optional ABI 2 callback for host-authorized read-only capture.
 * The chunk is borrowed only during this call. No subscription grant is implied.
 */
CX_EXPORT cx_status CX_CALL cx_plugin_capture(cx_instance instance,
                                              const uint8_t *chunk, uint32_t len);
#ifdef __cplusplus
}
#endif
#endif
