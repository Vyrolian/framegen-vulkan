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
