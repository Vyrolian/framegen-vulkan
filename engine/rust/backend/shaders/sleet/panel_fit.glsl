// SPDX-License-Identifier: GPL-3.0-or-later

// Measure a side panel in distances from its screen edge. Its fixed
// divider and independently sliding edge must span at least one vertical half.
// Each side has one workgroup. A header may cover the upper half.
shared uvec4 panelRanks[4];
shared uvec2 panelEnds[4];
shared float alignment[4];
shared vec3 panelStill[4];
shared float moving[4];
// Compare the two projections with a stationary hypothesis across the
// exposed view. A modal overlay can produce large unsupported vectors.
float worldSupport(int side,float edge,int lane,int group){
    vec2 origin=vec2(lane%16,lane/16);
    vec2 residual=vec2(0.);
    float movingTaps=0.;
    for(int k=0;k<25;k++){
        vec2 d=(vec2(k%5,k/5)+.5)/5.;
        vec2 p=(origin+d)/vec2(16.,8.);
        p=vec2(mix(edge,2560.,p.x),p.y*1440.);
        float clearance=p.x-edge;
        if(side!=0)p.x=2560.-p.x;
        vec2 v=textureLod(denseMotion,p/vec2(2560.,1440.),0).xy*2.;
        // Validate on neighboring pixels outside the matching window.
        // Rechecking the original sample rewards false tracks in a fade.
        vec2 delta=vec2((k%2==0)?1.:-1.,(k%4<2)?1.:-1.)*12.;
        p+=delta;
        if(clearance<=abs(v.x)+abs(delta.x) || p.x<=abs(v.x) ||
           2560.-p.x<=abs(v.x) || min(p.y,1440.-p.y)<=abs(v.y))continue;
        float still=rgbDistance(readA(p),readC(p));
        float match=rgbDistance(readA(p+v),readC(p-v));
        residual+=min(vec2(still,match),vec2(.15));
        movingTaps+=smoothstep(1.,4.,length(v));
    }
    float gain=(residual.x-residual.y)/(.12+residual.x+residual.y);
    float vote=smoothstep(.02,.18,gain)*movingTaps/25.;
    float support=subgroupAdd(vote);
    if(gl_SubgroupInvocationID==0u)moving[group]=support;
    barrier();
    return (moving[0]+moving[1]+moving[2]+moving[3])/128.;
}
vec3 panelMoments(vec2 x,float y,int side){
    if(side!=0)x=2560.-x;
    vec2 a=vec2(x.x,y),b=vec2(x.y,y),d=vec2(2.,0.);
    float u=readA(a+d).g-readA(a-d).g;
    float v=readC(b+d).g-readC(b-d).g;
    return vec3(u*u,v*v,u*v);
}
float panelCorrelation(vec3 moments){
    return moments.z*inversesqrt(max(.01,moments.x*moments.y));
}
void fitPanel(int side){
    int lane=int(gl_LocalInvocationIndex);
    uvec4 best=uvec4(0);
    uvec2 outside=uvec2(0);
    for(int col=lane;col<1280;col+=128){
        int x=side==0 ? col : 2560-col;
        vec2 sum=vec2(0.),signs=vec2(0.),top=vec2(0.),topSign=vec2(0.);
        [[unroll]] for(int i=0;i<16;i++){
            vec2 uv=vec2(x,i*90+45)/vec2(2560,1440);
            vec4 a=gatherCurve(textureGather(first,uv,1)),b=gatherCurve(textureGather(last,uv,1));
            vec2 l=vec2(a.w,b.w),r=vec2(a.z,b.z);
            vec2 d=r-l;
            if(i==8){top=sum;topSign=signs;}
            signs+=step(vec2(.016),abs(d))*sign(d);
            sum+=d;
        }
        vec2 strength=max(abs(top),abs(sum-top))*(255./8.);
        vec2 votes=max(abs(topSign),abs(signs-topSign));
        bvec2 valid=greaterThanEqual(votes,vec2(7.));
        // Prefer the outermost equally continuous edge. Interior grid
        // lines can have higher contrast than the border over the scene.
        vec2 rank=mix(vec2(0.),votes,valid);
        if(col>=16 && col<512){
            if(min(rank.x,rank.y)>0. && sum.x*sum.y>0. && min(strength.x,strength.y)>7.)
                best.x=max(best.x,(uint(min(votes.x,votes.y))<<12)+uint(2048-col));
            if(max(rank.x,rank.y)>0. && max(strength.x,strength.y)>12.)
                best.w=max(best.w,(uint(max(votes.x,votes.y))<<12)+uint(2048-col));
        }
        if(col>=320){
            // A single weak sample must not switch a panel border to an
            // interior line. Keep the outer continuous edge as a second fit.
            outside=max(outside,mix(uvec2(0),uvec2(col),greaterThanEqual(votes,vec2(6.))));
            if(rank.x>0.)best.y=max(best.y,(uint(rank.x)<<11)+uint(col));
            if(rank.y>0.)best.z=max(best.z,(uint(rank.y)<<11)+uint(col));
        }
    }
    best=subgroupMax(best);
    outside=subgroupMax(outside);
    int group=int(gl_SubgroupID);
    if(gl_SubgroupInvocationID==0u){
        panelRanks[group]=best;
        panelEnds[group]=outside;
    }
    barrier();
    best=max(max(panelRanks[0],panelRanks[1]),max(panelRanks[2],panelRanks[3]));
    outside=max(max(panelEnds[0],panelEnds[1]),max(panelEnds[2],panelEnds[3]));
    int rail=2048-int(best.x&4095u);
    ivec2 strong=ivec2(best.yz&2047u);
    outside=mix(outside,uvec2(strong),equal(outside,uvec2(0)));
    ivec2 border=strong;
    if(min(strong.x,strong.y)>rail+128 && (strong.x!=strong.y || any(notEqual(outside,uvec2(strong))))){
        // Compare all four pairs in panel coordinates. Common gradient
        // direction survives a change in opacity. Repeated borders alone
        // do not explain a translation of the interior texture.
        ivec2 proposal=ivec2((group&1)!=0?outside.x:uint(strong.x),
                             (group&2)!=0?outside.y:uint(strong.y));
        // Zero translation is also a candidate when neither edge search
        // returned a common border. Evaluate it on the shared interior.
        vec3 still=vec3(0.);
        vec3 moments=vec3(0.);
        float extent=float(min(strong.x,strong.y)-rail-12);
        for(int i=int(gl_SubgroupInvocationID);i<512;i+=32){
            float offset=6.+extent*(float((i*197)%512)+.5)/512.;
            float y=(float(i)+.5)*1440./512.;
            moments+=panelMoments(vec2(proposal)-offset,y,side);
            // Split the shared stationary fit across the four subgroups.
            if((i/32)%4==group)
                still+=panelMoments(vec2(min(strong.x,strong.y))-offset,y,side);
        }
        still=subgroupAdd(still);
        if(gl_SubgroupInvocationID==0u)panelStill[group]=still;
        moments=subgroupAdd(moments);
        if(gl_SubgroupInvocationID==0u)
            alignment[group]=abs(proposal.x-proposal.y)<=64?panelCorrelation(moments):-1.;
        barrier();
        // A near tie is common at the end of a subpixel slide.
        // Require the same margin to replace the border with any fit.
        const float minimumCorrelation=.45, improvement=.05;
        float quality=alignment[0];
        for(int i=1;i<4;i++){
            if(alignment[i]>max(minimumCorrelation,quality+improvement)){
                quality=alignment[i];
                border=ivec2((i&1)!=0?outside.x:uint(strong.x),
                             (i&2)!=0?outside.y:uint(strong.y));
            }
        }
        still=panelStill[0]+panelStill[1]+panelStill[2]+panelStill[3];
        float fixedScore=panelCorrelation(still);
        // A border can disappear into a changing background. Keep the
        // wider footprint when the texture supports staying put.
        if(border.x!=border.y && fixedScore>max(minimumCorrelation,quality+improvement))
            border=ivec2(max(border.x,border.y));
    }
    int a=border.x,b=border.y;
    // A single visible endpoint supports a panel, but no displacement.
    if(min(a,b)==0){
        rail=2048-int(best.w&4095u);
        a=b=max(a,b);
    }
    bool valid=min(a,b)>rail+128 && abs(a-b)<=64;
    // w stores panel validity plus the fraction of the exposed view supporting motion.
    float support=0.;
    if(valid)support=worldSupport(side,float(max(a,b)),lane,group);
    if(lane==0)imageStore(outputChoice,side==0?leftPanel:rightPanel,vec4(rail,a,b,float(valid)+support));
}
