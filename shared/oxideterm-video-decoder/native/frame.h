// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#pragma once
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif
// The platform owns the locked NV12 planes until ot_release. Never borrow
// from a decoder sample after that point, including during a stream reset.
typedef struct {
    void *owner;
    const uint8_t *y, *uv;
    size_t y_pitch, uv_pitch;
    uint32_t width, height;
    uint32_t full_range, bt709;
} ot_frame;

int ot_supported(int codec);
void *ot_open(int codec, uint32_t width, uint32_t height,
              const uint8_t *sps, size_t ns, const uint8_t *pps, size_t np);
int ot_submit(void *session, const uint8_t *data, size_t len, ot_frame *frame);
int ot_map(ot_frame *frame);
void ot_unmap(ot_frame *frame);
typedef struct {
    void *sample;
    const uint8_t *pixels;
    uint32_t x,y,width,height,sx,sy,stride,bgra;
    void *aux;
    uint32_t mode; // 0: video, 1: RDP 420, 2/3: RDP 444 / 444v2
} ot_layer;
int ot_render(void *target, uint32_t w, uint32_t h, const ot_layer *layers, size_t count);
void ot_release(ot_frame *frame);
void ot_close(void *session);
#ifdef __cplusplus
}
#endif
