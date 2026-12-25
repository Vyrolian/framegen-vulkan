// SPDX-License-Identifier: GPL-3.0-or-later
// Compare the fine contrast of the two sources in one of the 9216 patches of a 128x72 lattice, and add it to the sums:
// the signed, absolute and squared change of contrast and the samples that stay the same, the contrast that changes
// together with its samples, and how well the changed patches still match.
void comparePatch(uint i,inout vec4 sum,inout float changeMass,inout vec4 aligned){
    ivec2 p=ivec2(i%128u,i/128u)*20+ivec2(4);
    vec2 lo=vec2(1.),hi=vec2(0.);
    float stable=0.;
    float peak=0.;
    vec4 a,b;
    for(int j=0;j<4;j++){
        ivec2 q=p+ivec2(j%2,j/2)*11;
        // The input textures are sampled color centers, not full-resolution images.
        vec2 uv=(vec2(q)+.5)/vec2(2560.,1440.);
        vec2 value=vec2(dot(textureLod(first,uv,0).rgb,vec3(1./3.)),dot(textureLod(last,uv,0).rgb,vec3(1./3.)));
        a[j]=value.x;b[j]=value.y;
        lo=min(lo,value);hi=max(hi,value);
        peak=max(peak,abs(value.x-value.y));
        stable+=float(abs(value.x-value.y)<.02);
    }
    // For each changed patch fit a local brightness offset and
    // positive contrast scale. A dissolve or a change of focus
    // can preserve the edge even when every sample changes.
    a-=dot(a,vec4(.25));b-=dot(b,vec4(.25));
    float sharedEnergy=sqrt(dot(a,a)*dot(b,b));
    // A single bright edge can outweigh thousands of displaced
    // details. Bound the contribution of each patch and roll off
    // below the same contrast floor as the change detector.
    float weight=1./(sharedEnergy+.035*.035);
    vec2 match=vec2(dot(a,b),sharedEnergy)*weight;
    if(peak>.02)aligned+=vec4(peak*match,match);
    vec2 energy=hi-lo;
    vec2 delta=max(vec2(0.),min(vec2(.4),energy)-energy.yx-.035);
    float change=delta.x-delta.y;
    // An edge losing contrast during a dissolve need not disappear.
    // Count how much of the changed edge energy also has a large
    // change in the underlying samples.
    changeMass+=abs(change)*float(peak>.19);
    sum+=vec4(change,abs(change),change*change,stable);
}
