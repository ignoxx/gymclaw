// Safe C shim for libheif HEIC/HEIF decoding into Blood-owned RGBA8 buffers (zero std.Unsafe).
#include <libheif/heif.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>

int32_t gymclaw_heif_probe(const uint8_t *data, size_t len, uint32_t *out_w, uint32_t *out_h) {
    if (!data || len == 0 || !out_w || !out_h) return -1;
    struct heif_context *ctx = heif_context_alloc();
    if (!ctx) return -1;

    struct heif_error err = heif_context_read_from_memory_without_copy(ctx, data, len, NULL);
    if (err.code != heif_error_Ok) {
        heif_context_free(ctx);
        return -1;
    }

    struct heif_image_handle *handle = NULL;
    err = heif_context_get_primary_image_handle(ctx, &handle);
    if (err.code != heif_error_Ok || !handle) {
        heif_context_free(ctx);
        return -1;
    }

    int w = heif_image_handle_get_width(handle);
    int h = heif_image_handle_get_height(handle);
    heif_image_handle_release(handle);
    heif_context_free(ctx);

    if (w <= 0 || h <= 0) return -1;
    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    return 0;
}

int32_t gymclaw_heif_decode_rgba(
    const uint8_t *data,
    size_t len,
    uint8_t *dst,
    size_t cap,
    uint32_t *out_w,
    uint32_t *out_h
) {
    if (!data || len == 0 || !dst || !out_w || !out_h) return -1;
    struct heif_context *ctx = heif_context_alloc();
    if (!ctx) return -1;

    struct heif_error err = heif_context_read_from_memory_without_copy(ctx, data, len, NULL);
    if (err.code != heif_error_Ok) {
        heif_context_free(ctx);
        return -1;
    }

    struct heif_image_handle *handle = NULL;
    err = heif_context_get_primary_image_handle(ctx, &handle);
    if (err.code != heif_error_Ok || !handle) {
        heif_context_free(ctx);
        return -1;
    }

    struct heif_image *img = NULL;
    err = heif_decode_image(handle, &img, heif_colorspace_RGB, heif_chroma_interleaved_RGBA, NULL);
    if (err.code != heif_error_Ok || !img) {
        heif_image_handle_release(handle);
        heif_context_free(ctx);
        return -1;
    }

    int w = heif_image_get_width(img, heif_channel_interleaved);
    int h = heif_image_get_height(img, heif_channel_interleaved);
    int stride = 0;
    const uint8_t *plane = heif_image_get_plane_readonly(img, heif_channel_interleaved, &stride);
    if (!plane || w <= 0 || h <= 0 || stride < w * 4) {
        heif_image_release(img);
        heif_image_handle_release(handle);
        heif_context_free(ctx);
        return -1;
    }

    size_t row_bytes = (size_t)w * 4;
    size_t total_bytes = row_bytes * (size_t)h;
    if (total_bytes > cap) {
        heif_image_release(img);
        heif_image_handle_release(handle);
        heif_context_free(ctx);
        return -2;
    }

    for (int y = 0; y < h; y++) {
        memcpy(dst + (size_t)y * row_bytes, plane + (size_t)y * (size_t)stride, row_bytes);
    }

    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    heif_image_release(img);
    heif_image_handle_release(handle);
    heif_context_free(ctx);
    return 0;
}
