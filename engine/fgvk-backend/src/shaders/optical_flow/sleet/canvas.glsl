// SPDX-License-Identifier: GPL-3.0-or-later
// Sleet works on 2560x1440 pictures in 8-bit SDR. Sources of another size or encoding are drawn on such a canvas first.
// LINEAR sources hold scRGB, PQ sources HDR10. The curve below puts their whole range on the canvas: dark and middle
// tones look like SDR, 200 nits come out at 0.73, and brighter light gets closer and closer to one.
const vec2 canvasSize=vec2(2560.,1440.);
#if defined(LINEAR) || defined(PQ)
#ifdef PQ
const float m1=.1593017578125,m2=78.84375,c1=.8359375,c2=18.8515625,c3=18.6875;
vec3 nits(vec3 v){
    vec3 p=pow(clamp(v,0.,1.),vec3(1./m2));
    return 10000.*pow(max(p-c1,0.)/(c2-c3*p),vec3(1./m1));
}
vec3 signal(vec3 n){
    vec3 p=pow(clamp(n/10000.,0.,1.),vec3(m1));
    return pow((c1+c2*p)/(1.+c3*p),vec3(m2));
}
#else
vec3 nits(vec3 v){return 80.*v;}
vec3 signal(vec3 n){return n/80.;}
#endif
// Colours outside BT.709 are negative in scRGB. The curve keeps their sign.
vec3 toCanvas(vec3 v){
    vec3 n=nits(v);
    return sign(n)*pow(abs(n)/(abs(n)+200.),vec3(1./2.2));
}
vec3 fromCanvas(vec3 v){
    vec3 p=pow(min(abs(v),.996),vec3(2.2));
    return signal(sign(v)*200.*p/(1.-p));
}
#else
vec3 toCanvas(vec3 v){return v;}
vec3 fromCanvas(vec3 v){return clamp(v,0.,1.);}
#endif
