// SPDX-License-Identifier: GPL-3.0-or-later
// One invocation owns the same 2x2 quad in every HUD pass. A tile covers 32x32 pixels at every size: the network looks
// at strokes, and those are a few pixels wide in any picture.
#include "picture.glsl"
layout(local_size_x=16,local_size_y=16) in;
layout(binding=16) uniform sampler pointSampler;
layout(binding=32) uniform texture2D originalA;
layout(binding=33) uniform texture2D originalB;

ivec2 quadOrigin(){return ivec2(gl_GlobalInvocationID.xy)*2;}
ivec2 corner(int k){return ivec2(k&1,k>>1);}
vec3 readSource(int slot,ivec2 p){
    p=clamp(p,ivec2(0),ivec2(WIDTH,HEIGHT)-1);
    vec3 inputColor=slot==0?texelFetch(sampler2D(originalA,pointSampler),p,0).rgb:
                           texelFetch(sampler2D(originalB,pointSampler),p,0).rgb;
#ifdef HIGH_PRECISION
    // Floating point SDR can exceed the range used to bound the network.
    if(CURVE==0)return clamp(inputColor,0.,1.);
#endif
    return toCurve(inputColor);
}

#ifndef DETECT
layout(binding=34) uniform utexture2D tileFlags;
uint flags(ivec2 tile){return texelFetch(usampler2D(tileFlags,pointSampler),tile,0).r;}
bool selected(){return (flags(ivec2(gl_WorkGroupID.xy))&4u)!=0u;}
#endif
