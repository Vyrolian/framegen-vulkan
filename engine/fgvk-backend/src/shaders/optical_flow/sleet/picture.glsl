// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Pictures have any size. Motion, grids and every distance count in units of a 2560x1440 picture instead, for which
// the model was made: one unit is one pixel there, and 0.75 pixels at 1920x1080. Only passes that read or write single
// pixels need the real size. It is known when a pipeline is built, so at 2560x1440 the compiler drops the conversion.
layout(constant_id=1) const int WIDTH=2560;
layout(constant_id=2) const int HEIGHT=1440;
const bool SAME=WIDTH==2560 && HEIGHT==1440;

// More than 8 bits: the 16-bit pictures of 10-bit SDR, or HDR on the curve of transfer.glsl.
#ifdef HIGH_PRECISION
#define PICTURE rgba16f
// Some GPUs cut a value off when they store it with 16 bits. Round it to such a value first, so that a colour that did
// not change comes back as it was.
vec3 stored(vec3 v){return uintBitsToFloat((floatBitsToUint(v)+0x1000u)&0xffffe000u);}
#else
#define PICTURE rgba8
vec3 stored(vec3 v){return v;}
#endif

#include "transfer.glsl"

// The centre of a pixel in units.
vec2 place(ivec2 q){
    vec2 at=vec2(q)+.5;
    return SAME?at:at*vec2(2560.,1440.)/vec2(WIDTH,HEIGHT);
}
