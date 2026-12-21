// SPDX-License-Identifier: GPL-3.0-or-later

// Sleet fits a displacement from the midpoint to the first source.
// The midpoint variant keeps its original arithmetic and has no timing buffer.
#ifdef TIMED
layout(binding=0) uniform Constants { layout(offset=28) float timestamp; };
#define TO_FIRST(v) ((v)*(2.*timestamp))
#define TO_LAST(v) ((v)*(2.*(1.-timestamp)))
#define TEMPORAL(a,b) mix(a,b,timestamp)
float visibilityAtTime(float visibility){
    float a=(1.-visibility)*(1.-timestamp),b=visibility*timestamp;
    return b/(a+b);
}
#else
#define TO_FIRST(v) v
#define TO_LAST(v) v
#define TEMPORAL(a,b) (.5*((a)+(b)))
#define visibilityAtTime(v) v
#endif
const vec2 outputSize=vec2(2560.,1440.);
const vec2 pixel=1./outputSize;
const vec2 extent=vec2(896,464);

vec4 screenEvidence(vec2 loc){
    vec2 p=clamp(loc*.125,vec2(.5),vec2(319.5,179.5));
    return textureLod(competingMotion,(p+vec2(strokeOrigin))/extent,0);
}

// During a horizontal turn, motion tends to grow towards the rim.
// The exposed strip has no two-source match. Extrapolate from the
// inner camera fit only when it supports at least the local speed.
vec2 rimMotion(vec2 loc,vec2 cam){
    float x=clamp(loc.x,320.,outputSize.x-320.);
    float dist=abs(loc.x-x);
    if(dist<=145. || abs(cam.x)<=108.)return cam;
    vec2 grid=vec2(x,loc.y)*extent*pixel/8.;
    vec2 uv=(clamp(grid,vec2(.5),extent/8.-.5)+vec2(cameraOrigin))/extent;
    vec2 inner=textureLod(competingMotion,uv,0).xy;
    float ratio=dot(inner,cam)/dot(cam,cam);
    float agree=smoothstep(.96,1.04,ratio)*(1.-smoothstep(1.18,1.6,ratio));
    float weight=agree*smoothstep(108.,140.,abs(cam.x))*smoothstep(145.,290.,dist);
    weight*=smoothstep(.65,.95,abs(cam.x)/length(cam));
    float gain=min(.22,.31e-6*dist*abs(loc.x-outputSize.x*.5));
    return mix(cam,vec2(inner.x*(1.+gain),mix(inner.y,cam.y,.6)),weight);
}
