/* Bounded text output for the JSON replies of the examples. */
#ifndef CX_EXAMPLE_TEXT_BUFFER_H
#define CX_EXAMPLE_TEXT_BUFFER_H
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct { uint8_t *out; uint32_t capacity, length; bool failed; } text_buffer;

static void append(text_buffer *text, const char *format, ...) {
    char part[96];
    va_list args;
    va_start(args, format);
    int length = vsnprintf(part, sizeof part, format, args);
    va_end(args);
    if (length < 0 || (size_t)length >= sizeof part ||
        (uint32_t)length > text->capacity - text->length) {
        text->failed = true;
        return;
    }
    memcpy(text->out + text->length, part, (size_t)length);
    text->length += (uint32_t)length;
}
#endif
