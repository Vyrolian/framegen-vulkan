// SPDX-License-Identifier: GPL-3.0-or-later

// Measure directional agreement across a uniform 16 by 8 grid. Limit
// each region to one vote and downweight short or ambiguous matches.
// Local changes on their own do not establish camera motion.
shared vec2 directionSum[4];
float cameraSupport(){
    int k=int(gl_LocalInvocationIndex);
    ivec2 at=cameraOrigin+ivec2(k%16,k/16)*7+3;
    vec2 motion=imageLoad(outputChoice,at).xy;
    vec2 sum=subgroupAdd(motion/max(length(motion),32.));
    if(gl_SubgroupInvocationID==0u)directionSum[gl_SubgroupID]=sum;
    barrier();
    return length(directionSum[0]+directionSum[1]+directionSum[2]+directionSum[3])/128.;
}
// A local match has to explain both endpoints better than the camera
// does. All three foreground fits use the same symmetric comparison.
struct LayerSample {
    vec3 a,b;
    float da,db;
};
LayerSample sampleLayer(vec2 mid,vec2 flow,vec2 cam){
    vec2 left=mid+flow,right=mid-flow;
    vec3 a=readA(left),b=readC(right);
    float da=rgbDistance(a,readC(left-2.*cam));
    float db=rgbDistance(b,readA(right+2.*cam));
    return LayerSample(a,b,da,db);
}

// Compare a distinct slower translation against the camera reprojection
// using symmetric photometric error over a patch at the midpoint.
float compareMotion(vec2 mid,vec2 v,vec2 cam){
    float support=0.,bad=0.;
    for(int i=0;i<9;i++){
        vec2 p=mid+(vec2(i%3,i/3)-1.)*6.;
        LayerSample pair=sampleLayer(p,v,cam);
        float err=rgbDistance(pair.a,pair.b);
        float distinct=smoothstep(.03,.18,min(pair.da,pair.db));
        float match=1.-smoothstep(.025,.16,err);
        support+=distinct*match;
        bad+=1.-match;
    }
    return (support-.22*bad)/9.;
}
// A subgroup evaluates one 16x16 tile. Keep the lowest lane on tied
// scores, including the case where every candidate is rejected.
vec4 bestMotion(vec4 flow,float score,out float peak){
    peak=subgroupMax(score);
    int id=subgroupMin(score==peak?int(gl_SubgroupInvocationID):32);
    return subgroupShuffle(flow,uint(id));
}
vec2 bestMotion(vec2 flow,float score,out float peak){return bestMotion(vec4(flow,0.,0.),score,peak).xy;}

vec2 denseSeed(vec2 pos){
    ivec2 site=clamp(ivec2(pos*vec2(896,464)/vec2(2560,1440)),ivec2(0),ivec2(895,463));
    return 2.*texelFetch(denseMotion,site,0).xy;
}

vec4 surfaceMotion(vec2 mid,vec4 camera,float consensus){
    int lane=int(gl_SubgroupInvocationID);
    vec2 cam=camera.xy;
    vec2 q=mid+(vec2(lane%4,lane/4%4)-1.5)*15.;
    ivec2 c=clamp(ivec2(q*vec2(448,232)/vec2(2560.,1440.)),ivec2(0),ivec2(447,231));
    // Pair each dense match with the alternate from the same site.
    // Missing alternates have zero speed and fail the parallax test.
    vec2 motion=lane<16?texelFetch(denseMotion,c*2+1,0).xy:imageLoad(outputChoice,c).xy;
    vec2 f=2.*motion;
    float speed=length(cam);
    // Parallax gives a second speed along the camera direction. A
    // transverse mismatch larger than a patch radius is a different
    // motion family and must be solved by the local field instead.
    vec2 axis=cam/max(speed,1.);
    float along=dot(f,axis);
    float across=length(f-axis*along);
    // Bound layer ownership at long baselines. In wide sweeps the two
    // endpoints can agree on a patch yet miss its true middle position
    // by more than the patch radius. Fade back to the original estimate.
    float within=1.-smoothstep(80.,112.,length(f));
    bool valid=within>0. && consensus>2./3. && max(camera.z,camera.w)<.5 && speed>55. &&
        along>.33*speed && along<.84*speed && across<8. &&
        all(lessThan(abs(mid-vec2(1280,720))+abs(cam)*1.25,vec2(1280,720)));
    float score=valid?compareMotion(mid,f,cam):-1.;
    float best;
    vec2 flow=bestMotion(f,score,best);
    if(best>.30){
        vec2 refined=flow+vec2(lane%3,lane/3)-1.;
        float m=lane<9?compareMotion(mid,refined,cam):-1.;
        flow=bestMotion(refined,m,best);
    }
    // Require a resolved match. A flat color or repeated stripe can
    // look as convincing as a correct match over many displacements.
    if(best>.12){
        vec2 shift=vec2(0.);
        float d=float(lane%4)*1.57079633;
        shift=(lane<4?5.:10.)*vec2(cos(d),sin(d));
        float runner=lane<8?compareMotion(mid,flow+shift,cam):-1.;
        float other=subgroupMax(runner);
        best*=smoothstep(.015,.14,best-other);
    }
    float weight=best*(1.-smoothstep(80.,112.,length(flow)))*smoothstep(2./3.,.8,consensus);
    return vec4(flow,weight,0.);
}

// Estimate a coherent secondary motion from overlapping source patches.
float matchLayer(vec2 mid,vec2 flow,float stepLen,vec2 cam){
    vec3 acc=vec3(0.); float acc2=0.;float good=0.,power=0.,sharedWeight=0.;
    // Give the compiler all 36 independent texture addresses at once.
    // Preserve the accumulation order and every candidate.
    [[unroll]] for(int i=0;i<36;i++){
        vec2 p=mid+(vec2(i%6,i/6)-2.5)*stepLen;
        LayerSample pair=sampleLayer(p,flow,cam);
        float ma=smoothstep(.04,.33,pair.da),mb=smoothstep(.04,.33,pair.db);
        float e=rgbDistance(pair.a,pair.b);
        float w=min(ma,mb);
        vec3 color=(pair.a+pair.b)*.5;
        float sim=w/(1.+12.*e);
        acc+=color*sim;
        acc2+=dot(color,color)*sim;
        good+=sim;
        power+=max(ma,mb);
        sharedWeight+=w;
    }
    float var=acc2-dot(acc,acc)/max(.0001,good);
    float quality=good/(2.+.45*power+.55*sharedWeight);
    return quality*smoothstep(.04,.65,var)-length(flow)*.003;
}

vec4 secondaryMotion(vec2 mid,vec2 cam){
    int lane=int(gl_SubgroupInvocationID);
    vec2 pos=mid+vec2(lane%8-3.5,lane/8-1.5)*vec2(6.,12.);
    vec2 seed=denseSeed(pos);
    bool ok=length(seed)<min(.52*length(cam),32.);
    LayerSample pair=sampleLayer(pos,vec2(0.),cam);
    vec2 change=subgroupAdd(smoothstep(vec2(.045),vec2(.26),vec2(pair.da,pair.db)));
    vec2 detail=subgroupAdd(vec2(dot(pair.a,pair.a),dot(pair.b,pair.b)));
    vec3 sa=subgroupAdd(pair.a),sb=subgroupAdd(pair.b);
    detail-=vec2(dot(sa,sa),dot(sb,sb))/32.;
    if(min(change.x,change.y)<3. || min(detail.x,detail.y)<.3 || subgroupAdd(int(ok))<2)
        return vec4(0.);

    // Include a symmetric search so thin, independently rotating pieces
    // can keep a match even when no coarse patch voted for them.
    // Five by five displacement hypotheses plus a seven-point ring.
    const float ringStep=.897598;
    vec2 trial=lane<25?vec2(lane%5,lane/5)*6.-vec2(12.,12.):vec2(cos(float(lane)*ringStep),sin(float(lane)*ringStep))*3.;
    // Keep a single copy of the unrolled patch comparison in this loop.
    float best=-1.;
    vec2 flow=vec2(0.);
    for(int k=0;k<2;k++){
        vec2 f=k==1?seed:trial;
        float score=k==1 && !ok?-1.:matchLayer(mid,f,5.,cam);
        if(score>best){flow=f;best=score;}
    }
    float peak;
    // Keep the stop test inside the fixed two-step loop. The subgroup
    // must agree on each winner before refining it at the next scale.
    for(int it=0;it<2;it++){
        flow=bestMotion(flow,best,peak);
        if(peak<=.08)break;
        vec2 stepv=vec2(lane%5,lane/5)-2.;
        flow+=stepv*(it==0?1.35:.5);
        best=lane<25?matchLayer(mid,flow,it==0?5.:4.,cam):-1.;
    }
    flow=bestMotion(flow,best,peak);
    float speed=length(flow);
    float support=smoothstep(.145,.49,peak)*(1.-smoothstep(15.,25.,speed));
    float dynamic=smoothstep(.4,1.4,speed);
    // Strong stationary evidence subtracts support, preventing icons
    // from claiming the moving scenery behind them.
    float core=(1.-smoothstep(10.,17.,speed))*support*(dynamic*1.6-.6)*smoothstep(.33,.63,peak);
    return vec4(flow*support,support,core);
}

// Look beyond the immediate patch for a second translation. Compare
// the two observations with each other and with their camera tracks.
float residualFit(vec2 mid,vec2 v,vec2 cam){
    float loss=0.,gap=0.;
    vec3 sum=vec3(0.);
    float power=0.;
    [[dont_unroll]] for(int i=0;i<9;++i){
        vec2 p=mid+(vec2(i%3,i/3)-1.)*7.;
        LayerSample pair=sampleLayer(p,v,cam);
        vec3 a=pair.a,b=pair.b;
        // Screen-fixed detail cannot establish support for either track.
        float stable=min(rgbDistance(a,readC(p+v)),rgbDistance(b,readA(p-v)));
        float w=smoothstep(.008,.04,stable);
        gap+=w*min(.24,min(pair.da,pair.db));
        loss+=w*min(.24,rgbDistance(a,b));
        vec3 c=.5*(a+b);
        sum+=c;
        power+=dot(c,c);
    }
    float detail=power-dot(sum,sum)/9.;
    return (gap-loss)/(.27+gap)*smoothstep(.004,.065,detail);
}

vec4 residualMotion(vec2 mid,vec2 cam){
    int lane=int(gl_SubgroupInvocationID);
    float speed=length(cam);
    // Take all eight neighbors at four radii. The outer rings allow a
    // surface to extend through a local failure of the dense estimate.
    int j=lane%8;
    if(j>=4)j++;
    vec2 dir=vec2(j%3-1,j/3-1);
    vec2 pos=mid+dir*(10.+26.*float(lane/8));
    vec2 v=denseSeed(pos);
    bool test=length(v)>5. && length(v)<.70*speed && length(v-cam)>24. &&
        all(lessThan(abs(mid-vec2(1280,720))+abs(v),vec2(1270,710)));
    if(subgroupAdd(int(test))<3)return vec4(0.);
    float peak;
    float score=test?residualFit(mid,v,cam):-1.;
    v=bestMotion(v,score,peak);
    if(peak>=.13){
        vec2 probe=v+vec2(lane%5,lane/5)-2.;
        score=lane<25?residualFit(mid,probe,cam):-1.;
        v=bestMotion(probe,score,peak);
    }
    float w=smoothstep(.12,.53,peak)*smoothstep(4.,9.,length(v))*smoothstep(24.,48.,length(v-cam));
    return vec4(v,w,peak);
}

// The three fits share a camera sample. Only the secondary field stores
// a premultiplied velocity. Publish each fit before starting the next
// search so earlier results need not stay live through the patch loops.
void trackForeground(float consensus){
    ivec2 tile=ivec2(gl_WorkGroupID.xy)*ivec2(4,1)+ivec2(gl_SubgroupID,0);
    vec2 mid=vec2(tile*16+8);
    ivec2 grid=ivec2(mid*vec2(112,58)/vec2(2560,1440));
    vec4 camera=imageLoad(outputChoice,cameraOrigin+grid);
    bool firstLane=gl_SubgroupInvocationID==0u;
    bool trackSlow=length(camera.xy)>=36. && consensus>=.5;
    vec4 residual=trackSlow?residualMotion(mid,camera.xy):vec4(0.);
    if(firstLane)imageStore(outputChoice,residualSite(tile),residual);
    vec4 surface=surfaceMotion(mid,camera,consensus);
    if(firstLane)imageStore(outputChoice,surfaceSite(tile),surface);
    vec4 secondary=trackSlow?secondaryMotion(mid,camera.xy):vec4(0.);
    if(firstLane)imageStore(outputChoice,secondarySite(tile),secondary);
}

// Grow the slow foreground over its boundary where the dense fit often
// follows the background. A single isolated patch cannot supply coverage.
// Read regional alpha and write beside the camera field on the same grid.
void foregroundCoverage(){
    ivec2 tile=ivec2(gl_WorkGroupID.xy)*ivec2(4,1)+ivec2(gl_SubgroupID,0);
    if(any(greaterThanEqual(tile,ivec2(112,58))))return;
    float hits=0.;
    for(int k=int(gl_SubgroupInvocationID);k<91;k+=32){
        ivec2 t=ivec2(k%7,k/7)-ivec2(3,6);
        ivec2 c=tile+t;
        if(any(lessThan(c,ivec2(0))) || any(greaterThanEqual(c,ivec2(112,58))))continue;
        float e=imageLoad(outputChoice,regionalOrigin+c).w;
        hits+=smoothstep(.32,.44,e);
    }
    float support=subgroupAdd(hits);
    // Bound the expansion to tiles that contain slow motion. Each
    // subgroup covers all 64 dense samples in its own tile.
    if(support>1.){
        int lane=int(gl_SubgroupInvocationID);
        float slow=0.;
        for(int k=lane;k<64;k+=32){
            ivec2 q=tile*8+ivec2(k%8,k/8);
            vec4 field=texelFetch(denseMotion,q,0);
            slow+=float(length(field.xy)<5. && field.z<.1);
        }
        support*=smoothstep(0.,2.,subgroupAdd(slow));
    }
    if(gl_SubgroupInvocationID==0u)
        imageStore(outputChoice,coverageOrigin+tile,vec4(smoothstep(1.,2.,support),0.,0.,0.));
}
