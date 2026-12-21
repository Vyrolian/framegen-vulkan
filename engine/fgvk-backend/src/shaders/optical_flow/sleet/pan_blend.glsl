// SPDX-License-Identifier: GPL-3.0-or-later

#include "pan_weights.glsl"

struct PanLayers {
    vec2 front,back;
    vec4 trace;
    vec2 quality;
    vec4 hits;
    vec2 confidence;
    float travel,camera,speed;
    vec2 agreement;
    PanState left,right;
};

vec4 slowAt(vec2 p){
    vec2 tile=clamp(p/16.,vec2(.5),vec2(159.5,89.5));
    return textureLod(competingMotion,(tile+vec2(nearOrigin))/extent,0);
}

// At the 2x2 lane centre, check whether the interpolated slow motion
// still aligns a small patch. Compare the spread of the matching colours.
vec2 panAgreementAt(vec2 p,vec2 v){
    float loss=0.,mass=0.,square=0.;
    vec3 sum=vec3(0.);
    for(int i=0;i<5;i++){
        vec2 t=i==4?p:p+vec2((i%2)*2-1,(i/2)*2-1)*2.;
        vec3 a=textureLod(first,(t+v)*pixel,0).rgb;
        vec3 b=textureLod(last,(t-v)*pixel,0).rgb;
        vec3 m=.5*(a+b);
        float gap=rgbDistance(a,b);
        float w=1./(1.+110.*gap*gap);
        sum+=m*w;
        square+=w*dot(m,m);
        mass+=w;
        loss+=min(gap,.24);
    }
    float spread=max(.0,square-dot(sum,sum)/mass);
    return vec2(1.-smoothstep(.12,.48,loss),smoothstep(.008,.13,spread));
}

vec2 unpackSlow(vec4 cell){return cell.xy/max(.01,cell.z);}

PanLayers selectPanLayers(vec2 p){
    vec2 tile=clamp(p/16.,vec2(.5),vec2(159.5,89.5));
    vec4 far=textureLod(competingMotion,(tile+vec2(farOrigin))/extent,0);
    vec4 near=slowAt(p);
    vec2 a=unpackSlow(near),b=far.xy;
    // A background projection can land on the subject in either source.
    // Trace that endpoint back to the midpoint before testing ownership.
    vec4 atA=slowAt(p+b),atB=slowAt(p-b);
    vec4 hitA=slowAt(p+b-unpackSlow(atA)),hitB=slowAt(p-b+unpackSlow(atB));
    vec2 u=textureLod(denseMotion,p*pixel,0).xy*2.;
    vec2 cam=sceneAt(p).xy;
    vec4 motion=vec4(length(a)/25.,length(b)/224.,length(u)/224.,length(cam)/224.);
    vec4 hits=vec4(atA.z,atB.z,hitA.z,hitB.z);
    vec4 detail=vec4(near.z,near.w,far.z,far.w*.125);
    vec4 alignment=vec4(length(u-a)/32.,length(u-b)/48.,length(cam-b)/80.,length(u)/28.);
    vec2 quality=vec2(0.);
    if(near.z>.004 && motion.y>.115)quality=panAgreementAt(p,a);
    vec4 trace=vec4(b-2.*unpackSlow(hitA),-b+2.*unpackSlow(hitB))*pixel.xyxy;
    motion=clamp(motion,0.,1.);
    detail=clamp(detail,0.,1.);
    alignment=clamp(alignment,0.,1.);
    // The first affine transform splits into the four geometry vectors
    // shared by this lane and eight colour vectors per pixel.
    PanState left=panGeometry(motion,hits,detail,alignment);
    PanState right=panGeometry(motion,hits.yxwz,detail,alignment);
    return PanLayers(a*pixel,b*pixel,trace,quality,hits,detail.xz,
                     motion.y,motion.w,alignment.w,alignment.xy,left,right);
}

// A unit weight on the original reconstruction anchors four alternatives.
// The network selects colours already present in the sources.
vec3 blendPanLayers(vec2 uv,PanLayers layers,vec3 c,vec3 a,vec3 b,float lock){
    vec4 hit=layers.hits;
    float strong=max(layers.confidence.x,max(max(hit.x,hit.y),max(hit.z,hit.w)));
    if(strong<=.008 || layers.travel<=.13 || lock>=1.)return c;
    // Leave exposed screen edges to the existing one-sided reconstruction.
    vec2 reach=max(2.75*abs(layers.back)*outputSize,vec2(224.*layers.camera));
    vec2 margin=min(uv,1.-uv)*outputSize-reach;
    float inside=smoothstep(4.,92.,min(margin.x,margin.y));
    if(inside==0.)return c;
    vec3 u=textureLod(first,uv+layers.front,0).rgb;
    vec3 v=textureLod(last,uv-layers.front,0).rgb;
    vec3 l=textureLod(first,uv+layers.back,0).rgb;
    vec3 r=textureLod(last,uv-layers.back,0).rgb;
    vec3 f=.5*(u+v),s=.5*(a+b),g=.5*(l+r);
    vec4 x0=6.*vec4(rgbDistance(u,v),rgbDistance(l,r),rgbDistance(a,b),rgbDistance(c,f));
    vec4 x1=6.*vec4(rgbDistance(c,l),rgbDistance(c,r),rgbDistance(c,a),rgbDistance(c,b));
    vec4 x2=6.*vec4(rgbDistance(u,l),rgbDistance(v,r),rgbDistance(a,l),rgbDistance(b,r));
    vec4 x3=6.*vec4(rgbDistance(f,l),rgbDistance(f,r),rgbDistance(c,g),rgbDistance(s,f));
    vec4 x4=6.*vec4(rgbDistance(a,u),rgbDistance(b,v),rgbDistance(a,r),rgbDistance(b,l));
    vec4 x5=6.*vec4(rgbDistance(c,u),rgbDistance(c,v),rgbDistance(c,s),rgbDistance(s,g));

    // Test each projected colour at its predicted and stationary positions
    // in the other source. Agreement there can reveal a transported copy.
    vec3 mateA=textureLod(last,uv+layers.trace.xy,0).rgb;
    vec3 mateB=textureLod(first,uv+layers.trace.zw,0).rgb;
    vec3 stillA=textureLod(last,uv+layers.back,0).rgb;
    vec3 stillB=textureLod(first,uv-layers.back,0).rgb;
    vec4 error=vec4(rgbDistance(l,mateA),rgbDistance(r,mateB),
                    rgbDistance(l,stillA),rgbDistance(r,stillB));
    vec4 x6=6.*error;
    vec4 x7=vec4(layers.quality,hit.zw*clamp(1.-x6.xy,0.,1.));
    PanState firstView=panEvidence(layers.left,x0,x1,x2,x3,x4,x5,x6,x7);
    PanState lastView=panEvidence(layers.right,x0,x1.yxwz,x2.yxwz,x3.yxzw,x4.yxwz,x5.yxzw,x6.yxwz,x7.xywz);
    vec4 score=panLogits(panHidden(firstView,lastView))
              +panLogits(panHidden(lastView,firstView)).xywz;
    vec4 w=exp(clamp(score,vec4(-14.),vec4(8.)));
    vec3 delta=w.x*(f-c)+w.y*(s-c)+w.z*(l-c)+w.w*(r-c);
    vec3 scene=c+delta/(1.+dot(w,vec4(1.)));

    // Only prefer the less occluded endpoint away from the subject.
    vec2 match=1.-smoothstep(vec2(.025),vec2(.15),min(error.xy,error.zw));
    vec2 prob=smoothstep(vec2(.04),vec2(.47),hit.zw)*match;
    float side=prob.x-prob.y;
    vec3 clean=side>0.?r:l;
    float away=1.-smoothstep(.04,.34,layers.confidence.x);
    float speed=smoothstep(.2,.87,layers.speed);
    float similar=1.-smoothstep(.08,.23,rgbDistance(s,clean));
    float clear=1.-smoothstep(.03,.26,rgbDistance(scene,clean));
    float odds=smoothstep(.085,.39,abs(side))*smoothstep(.04,.16,rgbDistance(l,r));
    float correct=odds*away*speed*max(similar,clear);
    scene=mix(scene,clean,.78*correct);

    // A matching subject can occlude the background in both sources.
    // Keep it only where the patch agrees and the two layers differ.
    float matchError=rgbDistance(u,v);
    float separation=min(rgbDistance(f,l),rgbDistance(f,r));
    float distinct=smoothstep(.045,.15,separation);
    float pair=1.-smoothstep(.03,.13,matchError);
    float cert=smoothstep(.04,.27,layers.confidence.x);
    float protect=pair*distinct*cert*layers.quality.x;
    float change=smoothstep(.03,.12,rgbDistance(scene,f));
    scene=mix(scene,f,change*protect*.9);

    float uncertain=smoothstep(.16,.39,matchError);
    float same=1.-smoothstep(.03,.18,min(rgbDistance(c,a),rgbDistance(c,b)));
    float weak=1.-smoothstep(.3,.85,layers.confidence.y);
    float veto=uncertain*max(same,weak)*(1.-correct);

    // Two inconsistent background samples can straddle a depth edge.
    // Preserve a resolved endpoint when the other projection disagrees.
    float chosen=1.-smoothstep(.02,.095,min(rgbDistance(c,l),rgbDistance(c,r)));
    float conflict=smoothstep(.05,.16,rgbDistance(l,r));
    float retain=chosen*conflict*(1.-correct);
    veto=max(veto,retain);

    // Both layers can have a good colour match at the same time.
    // Avoid cutting through a resolved surface when its colour and
    // the dense motion field agree on which layer is visible.
    float prefer=rgbDistance(c,g)-rgbDistance(c,f);
    float near=1.-smoothstep(.25,.65,layers.agreement.x);
    float far=max(1.-smoothstep(.41,.89,layers.agreement.y),smoothstep(.36,.82,layers.agreement.x));
    float keepFront=near*smoothstep(.035,.16,prefer);
    float keepBack=far*smoothstep(.035,.16,-prefer);
    float stable=max(keepFront,keepBack)*(1.-smoothstep(.04,.15,rgbDistance(l,r)));
    veto=max(veto,stable);
    float travel=smoothstep(.13,.31,layers.travel);
    return mix(c,scene,travel*(1.-veto)*inside*(1.-lock));
}
