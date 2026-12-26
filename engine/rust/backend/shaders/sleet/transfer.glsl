// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Sleet was made for SDR. It sees HDR pictures through the curve below, and what it draws goes back through it. The
// curve puts the whole range below one: dark and middle tones look like SDR, 200 nits come out at 0.73, and brighter
// light gets closer and closer to one. SDR pictures are used as they are. Like the size, the curve is known when a
// pipeline is built.
const int SCRGB=1,PQ=2;
layout(constant_id=3) const int CURVE=0;

const float m1=.1593017578125,m2=78.84375,c1=.8359375,c2=18.8515625,c3=18.6875;
vec3 nits(vec3 v){
    if(CURVE==SCRGB)return 80.*clamp(v,-65504.,65504.);
    vec3 p=pow(clamp(v,0.,1.),vec3(1./m2));
    return 10000.*pow(max(p-c1,0.)/(c2-c3*p),vec3(1./m1));
}
vec3 signal(vec3 n){
    if(CURVE==SCRGB)return n/80.;
    vec3 p=pow(clamp(n/10000.,0.,1.),vec3(m1));
    return pow((c1+c2*p)/(1.+c3*p),vec3(m2));
}
// Colours outside BT.709 are negative in scRGB. The curve keeps their sign.
vec3 toCurve(vec3 v){
    if(CURVE==0)return v;
    vec3 n=nits(v);
    return sign(n)*pow(abs(n)/(abs(n)+200.),vec3(1./2.2));
}
vec3 fromCurve(vec3 v){
    if(CURVE==0)return v;
    vec3 p=pow(min(abs(v),.9985),vec3(2.2));
    return signal(sign(v)*200.*p/(1.-p));
}
// A colour of one of the two sources.
#define LOOK(source,uv) toCurve(textureLod(source,uv,0.).rgb)
