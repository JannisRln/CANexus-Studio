#ifndef CANEXUS_TRACE_OBSERVER_H
#define CANEXUS_TRACE_OBSERVER_H
#include "canexus_capture.h"
#include <stdbool.h>

/** Limits of the experimental Trace observer contract, schema version 1. */
#define CX_OBSERVER_MAX_FRAMES 64u
#define CX_OBSERVER_MAX_NAME_BYTES 96u
#define CX_OBSERVER_MAX_TEXT_BYTES 256u
/** Smallest max_request_bytes a trace_observer.observe action may declare. */
#define CX_OBSERVER_REQUEST_BYTES 8060u
/** Request flag: the frames do not continue the previous request. */
#define CX_OBSERVER_RESTART 1u

/** Open a trace_observer.observe request: flags (u32), then one CXB2 CAN
 * chunk with the next frames of the stream. If *restart is set, frames are
 * missing before the first one or the position has jumped: forget everything
 * remembered from earlier frames. All pointers borrow the request. The chunk
 * names no source, session or counters (all zero).
 */
static inline cx_status cx_trace_observe_open(const uint8_t *p, size_t n,
    bool *restart, cx_capture_cursor *frames) {
    if (!p || !restart || !frames || n < 4) return CX_ERR_ARGUMENT;
    uint32_t flags = cx_le32(p);
    if (flags & ~CX_OBSERVER_RESTART) return CX_ERR_ARGUMENT;
    cx_status status = cx_capture_open(p + 4, n - 4, frames);
    if (status != CX_OK) return status;
    if (frames->transport != 1 || frames->events > CX_OBSERVER_MAX_FRAMES)
        return CX_ERR_ARGUMENT;
    *restart = (flags & CX_OBSERVER_RESTART) != 0;
    return CX_OK;
}
#endif
