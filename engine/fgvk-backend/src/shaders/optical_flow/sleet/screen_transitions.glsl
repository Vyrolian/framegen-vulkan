// SPDX-License-Identifier: GPL-3.0-or-later

// Screen-space reconstruction for zooms, slides, menus and lighting changes.
// These paths finish before the general motion grid is loaded.

// Propagate supported translations through gaps between letters.
// Use an observed displacement so distinct layers stay separate.
vec3 panelSlide(ivec2 p){
    ivec2 tile=p/16;
    vec2 pos=(vec2(p)+1.)/16.-.5;
    vec2 shift=vec2(0.);
    float peak=0.,mass=0.;
    vec3 offers[9];
    for(int i=0;i<9;i++){
        ivec2 site=tile+ivec2(i%3-1,i/3-1);
        vec3 offer=texelFetch(competingMotion,strokeOrigin+clamp(site,ivec2(0),ivec2(159,89)),0).xyz;
        vec2 d=vec2(site)-pos;
        float w=smoothstep(.43,.88,offer.z)/(1.+dot(d,d));
        offers[i]=vec3(offer.xy,w);
        if(w>peak){peak=w;shift=offer.xy;}
    }
    for(int i=0;i<9;i++){
        vec2 e=offers[i].xy-shift;
        mass+=offers[i].z*float(dot(e,e)<.3);
    }
    return vec3(shift*pixel,smoothstep(.23,1.15,mass));
}
vec3 resolveZoom(ivec2 q,float scale,vec3 slide){
    vec2 uv=(vec2(q)+.5)*pixel;
    vec2 delta=(uv-.5)*scale;
#ifdef TIMED
    delta/=1.+(1.-2.*timestamp)*scale;
#endif
    vec3 l=textureLod(first,uv+TO_FIRST(delta),0).rgb;
    vec3 r=textureLod(last,uv-TO_LAST(delta),0).rgb;
    if(slide.z<=0.)return TEMPORAL(l,r);
    vec3 a=textureLod(first,uv+TO_FIRST(slide.xy),0).rgb;
    vec3 b=textureLod(last,uv-TO_LAST(slide.xy),0).rgb;
    float moving=smoothstep(.04,.18,rgbDistance(a,b)-rgbDistance(l,r));
    return mix(TEMPORAL(l,r),TEMPORAL(a,b),slide.z*(1.-moving*(1.-slide.z)));
}

// Rigid screen layers translate along one axis. Pool votes over a wide
// neighborhood so a few letters can carry the flat area around them.
// Let adjacent integers support one another. Different parts of a
// rasterized contour often shift by a pixel more or less.
shared uint votes[512];
shared uint consensus;
vec3 fitLayer(ivec2 origin){
    int i=int(gl_LocalInvocationIndex);
    votes[i]=0u;votes[i+256]=0u;
    if(i==0)consensus=0u;
    barrier();
    for(int k=0;k<4;k++){
        ivec2 ij=ivec2((i%32-16)*2,i/32-8+(k/2)*8);
        ivec2 tile=origin/16+ivec2(2,0)+(k%2==0 ? ij : ij.yx);
        if(all(greaterThanEqual(tile,ivec2(0))) && all(lessThan(tile,ivec2(160,90)))){
            vec3 offer=texelFetch(competingMotion,localOrigin+tile,0).xyz;
            ivec2 v=ivec2(offer.xy*2.);
            int d=v.x+v.y;
            if(offer.z>.5 && (v.x==0 || v.y==0) && abs(d)>=5 && abs(d)<128){
                uint bin=uint(d+128+(v.x==0?256:0));
                for(int j=-1;j<=1;j++){
                    if(abs(d+j)>=128)continue;
                    uint at=uint(int(bin)+j);
                    uint w=j==0?4u:3u;
                    uint n=atomicAdd(votes[at],w)+w;
                    atomicMax(consensus,(n<<9)|at);
                }
            }
        }
    }
    barrier();
    float shift=float(int(consensus&255u)-128);
    // A subpixel translation divides its votes between adjacent offsets.
    // Use their midpoint near a tie and preserve exact integer matches.
    int peak=int(consensus&511u);
    float best=float(consensus>>9);
    float lo=float(votes[max(peak-1,0)]),hi=float(votes[min(peak+1,511)]);
    if(abs(shift)<127. && max(lo,hi)>.935*best && min(lo,hi)<.6*best)
        shift+=.5*sign(hi-lo);
    vec2 v=(consensus&256u)!=0u?vec2(0.,shift):vec2(shift,0.);
    return vec3(.5*v*pixel,.25*float(consensus>>9));
}
// Shared structural evidence carries the spaces between moving glyphs.
float movingSupport(ivec2 p,vec3 slide){
    if(slide.z<10.)return 0.;
    vec2 center=vec2(p)+1.;
#ifdef TIMED
    center+=(2.*timestamp-1.)*slide.xy*outputSize;
#endif
    vec2 at=center/16.-.5;
    ivec2 tile=ivec2(round(at));
    float sum=0.;
    for(int i=0;i<9;i++){
        ivec2 offset=ivec2(i%3-1,i/3-1);
        ivec2 site=tile+offset;
        vec3 s=texelFetch(competingMotion,localOrigin+clamp(site,ivec2(0),ivec2(159,89)),0).xyz;
        vec2 e=abs(s.xy-slide.xy*outputSize);
        vec2 d=vec2(site)-at;
        sum+=float(max(e.x,e.y)<.8)*s.z*max(0.,1.-.33*dot(d,d));
    }
    return smoothstep(.1,.8,sum);
}
vec3 resolveLayer(ivec2 q,vec3 slide,float support){
    vec2 uv=(vec2(q)+.5)*pixel;
    vec3 a=texelFetch(first,q,0).rgb,b=texelFetch(last,q,0).rgb;
    float diff=rgbDistance(a,b);
    // Without a correspondence, keep discontinuous content on one side.
    vec3 aligned=mix(TEMPORAL(a,b),a,smoothstep(.015,.05,diff));
    if(slide.z<10.)return aligned;

    vec2 u=uv+TO_FIRST(slide.xy),v=uv-TO_LAST(slide.xy);
    vec3 l=textureLod(first,u,0).rgb,r=textureLod(last,v,0).rgb;
    // Shifted strokes must be leaving their source positions.
    // Agreement between two unrelated samples cannot move static detail.
    float left=rgbDistance(l,textureLod(last,u,0).rgb);
    float right=rgbDistance(r,textureLod(first,v,0).rgb);
    if(any(greaterThan(abs(u-.5),vec2(.5)))){l=r;left=0.;}
    if(any(greaterThan(abs(v-.5),vec2(.5)))){r=l;right=0.;}
    float moving=max(support,smoothstep(.025,.08,max(diff,min(left,right))));
    if(moving<=0.)return aligned;
    // Recover the visible background from the endpoint where the
    // moving layer does not explain the sample at the destination.
    float coveredA=rgbDistance(a,textureLod(last,uv-2.*slide.xy,0).rgb);
    float coveredB=rgbDistance(b,textureLod(first,uv+2.*slide.xy,0).rgb);
    // A rasterized boundary can differ by one pixel from the interior.
    // Probe just inside the trailing contour before exposing background.
    if(min(coveredA,coveredB)>.01){
        vec2 stepIn=sign(slide.xy)*pixel;
        coveredA=min(coveredA,rgbDistance(a,textureLod(last,uv-2.*slide.xy-stepIn,0).rgb));
        coveredB=min(coveredB,rgbDistance(b,textureLod(first,uv+2.*slide.xy+stepIn,0).rgb));
    }
    vec3 under=coveredA<coveredB?b:a;
    float mismatch=rgbDistance(l,r);
    vec3 bg=mix(aligned,under,smoothstep(.02,.08,diff));
    // An exposed background can also yield a plausible shifted pair.
    // Prefer its original location unless both source sites moved or
    // the surrounding contours support this translation.
    float motion=max(support,smoothstep(.012,.065,min(left,right)-mismatch));
    vec3 surface=TEMPORAL(l,r);
    // A verified contour can have unequal antialias coverage in each source.
    float valid=1.-smoothstep(.035,.12,mismatch*(1.-.75*support));
    motion=max(motion,1.-smoothstep(.005,.028,mismatch));
    return mix(aligned,mix(bg,surface,motion*valid),moving);
}
// Three distinct regions. The fixed toolbar fades in place. The body
// translates while opacity changes. Immediately beyond its edge, only
// the unobscured source can show the background.
vec3 panelColor(ivec2 q,vec4 panel,float x,float direction){
    vec2 uv=(vec2(q)+.5)*pixel;
    float d=TEMPORAL(panel.y,panel.z);
    if(x>=d){
        vec3 a=texelFetch(first,q,0).rgb,b=texelFetch(last,q,0).rgb;
        if(x<panel.y)return b;
        if(x<panel.z)return a;
        return TEMPORAL(a,b);
    }
    float rail=panel.x+5.;
    if(x<=rail)return TEMPORAL(texelFetch(first,q,0).rgb,texelFetch(last,q,0).rgb);
    float a=x+panel.y-d,b=x+panel.z-d;
    vec3 ca=textureLod(first,uv+vec2(direction*(a-x)*pixel.x,0.),0).rgb;
    vec3 cb=textureLod(last,uv+vec2(direction*(b-x)*pixel.x,0.),0).rgb;
    if(a<rail+.5)return cb;
    if(b<rail+.5)return ca;
    return TEMPORAL(ca,cb);
}

// Reconstruct smooth motion during flashes using a quadratic B-spline.
// Adjacent workgroups share the same lattice in screen coordinates.
shared vec3 surfaceFlow[12];
shared vec3 overlayMotion[27];
vec3 overlayAt(vec2 local){
    vec2 q=local/8.;
    int j=int(q.x)+9*int(q.y);
    vec2 f=fract(q);
    return mix(mix(overlayMotion[j],overlayMotion[j+1],f.x),
               mix(overlayMotion[j+9],overlayMotion[j+10],f.x),f.y);
}

vec3 exposureColor(ivec2 pos,ivec2 local){
    vec2 xy=(vec2(local)+.5)/vec2(32.,16.);
    vec2 f=fract(xy);
    int index=int(xy.x);
    vec3 wx=vec3(.5*(1.-f.x)*(1.-f.x),.75-(f.x-.5)*(f.x-.5),.5*f.x*f.x);
    vec3 wy=vec3(.5*(1.-f.y)*(1.-f.y),.75-(f.y-.5)*(f.y-.5),.5*f.y*f.y);
    vec3 estimate=vec3(0.);
    [[unroll]] for(int i=0;i<9;i++)estimate+=wx[i%3]*wy[i/3]*surfaceFlow[index+i%3+4*(i/3)];
    vec2 flow=estimate.xy;
    vec2 uv=(vec2(pos)+.5)*pixel;
    vec3 a=textureLod(first,uv+TO_FIRST(flow*pixel),0).rgb;
    vec3 b=textureLod(last,uv-TO_LAST(flow*pixel),0).rgb;
    vec3 neutral=TEMPORAL(texelFetch(first,pos,0).rgb,texelFetch(last,pos,0).rgb);
    vec3 overlay=overlayAt(vec2(local)+.5);
    vec3 moving=mix(neutral,TEMPORAL(a,b),smoothstep(.2,.6,estimate.z));
    if(overlay.z<=0.)return moving;
    vec2 delta=overlay.xy*pixel/overlay.z;
    vec3 l=textureLod(first,uv+TO_FIRST(delta),0).rgb;
    vec3 r=textureLod(last,uv-TO_LAST(delta),0).rgb;
    return mix(moving,TEMPORAL(l,r),overlay.z);
}

// Reject isolated motion solutions and use the smooth neighborhood where
// projected patches do not agree. Affine fields have zero interior correction.
shared vec4 neighbors[9*8];
vec3 regularize(int i){
    int j=20+(i%5)+(i/5)*9;
    vec4 center=neighbors[j];
    vec2 accum=vec2(0.);
    float mass=0.;
    for(int k=0;k<25;k++){
        vec4 v=neighbors[j+(k%5-2)+(k/5-2)*9];
        vec2 delta=vec2(k%5,k/5)-2.;
        float weight=exp2(-.35*dot(delta,delta))*(.004+v.z*v.z);
        accum+=weight*v.xy;
        mass+=weight;
    }
    vec2 avg=accum/max(.00001,mass);
    // Carry the weight through the spline in homogeneous coordinates.
    // A weak knot should not pull its full neighborhood along with it.
    // Positive weights also keep the denominator valid on flat surfaces.
    float confidence=clamp(center.z,0.,1.);
    float w=.01+confidence*confidence;
    return vec3(mix(avg,center.xy,confidence)*w,w);
}
// Overlapping quadratic splines share controls across workgroup edges.
shared vec3 control[5*4];
vec2 motionAt(vec2 local){
    vec2 p=local/32.+.5;
    ivec2 i=ivec2(p);
    vec2 f=fract(p);
    vec3 wx=vec3(.5*(1.-f.x)*(1.-f.x),.75-(f.x-.5)*(f.x-.5),.5*f.x*f.x);
    vec3 wy=vec3(.5*(1.-f.y)*(1.-f.y),.75-(f.y-.5)*(f.y-.5),.5*f.y*f.y);
    vec3 v=vec3(0.);
    for(int k=0;k<9;k++)v+=wx[k%3]*wy[k/3]*control[i.x+k%3+5*(i.y+k/3)];
    return v.xy/v.z;
}

// The right half stores coverage and three centred colour moments.
// The surface and exposure paths use different layouts.
vec4 stationaryAt(vec2 pos){
    vec2 grid=clamp(pos*.125,vec2(0.),vec2(320.,180.));
    return textureLod(sampler2D(relightTexture,linearEdge),(grid+(vec2(secondGrid)+.5))/vec2(642,181),0);
}

// Both endpoints of an exposed pixel must refer to the world. Near
// a moving boundary only the unobstructed view can supply its color.
vec3 sceneColor(ivec2 q,vec4 lp,vec4 rp){
    vec2 pos=vec2(q)+.5;
    vec2 v=motionAt(vec2(q%ivec2(64,32))+.5);
    vec2 a=pos+TO_FIRST(v),b=pos-TO_LAST(v);
    vec2 leftEdge=lp.w>.5?lp.yz:vec2(0.);
    vec2 rightEdge=rp.w>.5?vec2(2560.)-rp.yz:vec2(2560.);
    vec2 clearance=min(vec2(a.x,b.x)-leftEdge,rightEdge-vec2(a.x,b.x));
    vec2 rows=vec2(a.y,b.y);
    clearance=min(clearance,min(rows,1440.-rows));
    if(max(clearance.x,clearance.y)<.5){
        a=b=pos;
        clearance=min(pos.x-leftEdge,rightEdge-pos.x);
    }
    a.x=clamp(a.x,leftEdge.x+.5,rightEdge.x-.5);
    b.x=clamp(b.x,leftEdge.y+.5,rightEdge.y-.5);
    float da=clearance.x,db=clearance.y;
    vec3 ca=textureLod(first,a*pixel,0).rgb;
    vec3 cb=textureLod(last,b*pixel,0).rgb;
    float phase=TEMPORAL(0.,1.);
    // Fuse the two motion-compensated observations continuously in
    // time. Use the first view as a reference where correspondence fails.
    float residual=rgbDistance(ca,cb);
    float r2=residual*residual*144.;
    float trust=1./(1.+r2*r2);
    float t=phase*trust/(1.-phase+phase*trust);
    float visibleA=smoothstep(.5,8.,da),visibleB=smoothstep(.5,8.,db);
    float whenA=(1.-t)*visibleA,whenB=t*visibleB;
    float share=whenB/max(.0001,whenA+whenB);
    share=mix(step(da,db),share,smoothstep(0.,.04,whenA+whenB));
    // Keep stationary detail in place and prevent the scene warp from
    // duplicating it elsewhere when a projected source is occluded.
    vec2 blocked=smoothstep(vec2(.02),vec2(.45),vec2(stationaryAt(a).x,stationaryAt(b).x));
    vec4 screen=stationaryAt(pos);
    float target=smoothstep(.02,.45,screen.x);
    float fit=screen.w*inversesqrt(max(.000001,screen.y*screen.z));
    float fade=smoothstep(.90,.96,fit);
    if(max(max(target,fade),max(blocked.x,blocked.y))==0.)return mix(ca,cb,share);
    vec3 u=texelFetch(first,q,0).rgb,w=texelFetch(last,q,0).rgb;
    float gain=sqrt(min(screen.y,screen.z)/max(.001,max(screen.y,screen.z)));
    float error=max(0.,rgbDistance(u,w)-(1.-gain));
    target=max(target,fade*(1.-smoothstep(.01,.08,error)));
    vec3 neutral=TEMPORAL(u,w);
    // If just one view sees the world, borrow its colour. Fall back
    // smoothly when it too disagrees with the local observations.
    vec2 match=vec2(rgbDistance(ca,neutral),rgbDistance(cb,neutral));
    vec2 donor=(1.-smoothstep(vec2(.035),vec2(.21),match))*(1.-blocked);
    vec3 fromA=mix(neutral,ca,donor.x);
    vec3 fromB=mix(neutral,cb,donor.y);
    ca=mix(ca,fromB,blocked.x*visibleB);
    cb=mix(cb,fromA,blocked.y*visibleA);
    return mix(mix(ca,cb,share),neutral,target);
}

// During exposure changes both halves of the relight image are in use.
// Fit stationary detail here instead. Four lanes cover one cell, and
// workgroups also collect a one-cell halo.
shared vec4 screenCells[40];
shared vec4 screenStats[27];
void loadScreenStats(ivec2 origin,int tid){
    int lane=int(gl_SubgroupID*32u+gl_SubgroupInvocationID);
    if(lane<160){
        int cell=lane/4;
        ivec2 tile=origin/8+ivec2(cell%10,cell/10)-1;
        tile=clamp(tile,ivec2(0),ivec2(319,179));
        ivec2 corner=ivec2(lane%2,lane/2%2);
        vec4 stats=vec4(0.);
        for(int k=0;k<4;k++){
            vec2 uv=vec2(8*tile+4*corner+2*ivec2(k%2,k/2)+1)*pixel;
            vec3 a=textureLod(first,uv,0).rgb,b=textureLod(last,uv,0).rgb;
            // Signed RGB gradients survive both additive lighting and
            // positive changes in contrast. Keep both axes for the fit.
            vec3 ax=a-subgroupShuffleXor(a,1u),bx=b-subgroupShuffleXor(b,1u);
            vec3 ay=a-subgroupShuffleXor(a,2u),by=b-subgroupShuffleXor(b,2u);
            float horizontal=dot(ax,ax)+dot(bx,bx);
            stats+=vec4(dot(ax,ax)+dot(ay,ay),dot(bx,bx)+dot(by,by),
                        dot(ax,bx)+dot(ay,by),horizontal);
        }
        stats+=subgroupShuffleXor(stats,1u);
        stats+=subgroupShuffleXor(stats,2u);
        if(lane%4==0)screenCells[cell]=.5*stats;
    }
    barrier();
    // Adjacent workgroups use the same observations at shared vertices.
    // Interpolate moments before normalizing.
    if(tid<27){
        int i=tid%9+10*(tid/9);
        screenStats[tid]=.25*(screenCells[i]+screenCells[i+1]+screenCells[i+10]+screenCells[i+11]);
    }
    barrier();
}

float screenConfidence(ivec2 q,vec3 a,vec3 b){
    vec2 site=(vec2(q%ivec2(64,16))+.5)*.125;
    vec2 f=fract(site);
    int i=int(site.x)+9*int(site.y);
    vec4 m=mix(mix(screenStats[i],screenStats[i+1],f.x),
               mix(screenStats[i+9],screenStats[i+10],f.x),f.y);
    float fit=m.z*inversesqrt(max(1.e-8,m.x*m.y));
    float detail=min(m.w,m.x+m.y-m.w);
    float gain=sqrt(min(m.x,m.y)/max(.0001,max(m.x,m.y)));
    // A single axis-aligned edge leaves one direction ambiguous. Also
    // require the pixel itself to agree with the local opacity change.
    float local=max(0.,rgbDistance(a,b)-(1.-gain));
    return smoothstep(.90,.96,fit)*smoothstep(.025,.125,detail)*(1.-smoothstep(.01,.08,local));
}

void writeRegistered(ivec2 q,vec3 moving){
    vec3 a=texelFetch(first,q,0).rgb,b=texelFetch(last,q,0).rgb;
    float fixedWeight=screenConfidence(q,a,b);
    imageStore(result,q,vec4(mix(moving,TEMPORAL(a,b),fixedWeight),1.));
}

vec3 dissolveAt(ivec2 q){
    vec3 a=texelFetch(first,q,0).rgb,b=texelFetch(last,q,0).rgb;
    return TEMPORAL(a,b);
}

void resolvePanelSurface(ivec2 p,ivec2 origin,int tid,vec4 lp,vec4 rp){
    // A 5 x 4 control patch needs a two-knot halo on all sides.
    if(tid<72){
        ivec2 at=origin/32+ivec2(tid%9,tid/9)-3;
        neighbors[tid]=texelFetch(relightField,clamp(at,ivec2(0),ivec2(80,45)),0);
    }
    barrier();
    if(tid<20)control[tid]=regularize(tid);
    barrier();
    for(int i=0;i<4;i++){
        ivec2 q=p+ivec2(i%2,i/2);
        float x=float(q.x)+.5;
        vec3 rgb;
        if(lp.w>.5 && x<TEMPORAL(lp.y,lp.z))rgb=panelColor(q,lp,x,1.);
        else if(rp.w>.5 && 2560.-x<TEMPORAL(rp.y,rp.z))rgb=panelColor(q,rp,2560.-x,-1.);
        else rgb=sceneColor(q,lp,rp);
        imageStore(result,q,vec4(rgb,1.));
    }
}

void resolveExposure(ivec2 p,ivec2 here,ivec2 origin,int tid){
    loadScreenStats(origin,tid);
    // A 64x16 tile uses a 9x3 overlay grid and a 4x3 scene grid.
    if(tid<27){
        ivec2 site=origin/8+ivec2(tid%9,tid/9);
        overlayMotion[tid]=texelFetch(relightField,site,0).xyz;
    }
    if(tid<12){
        ivec2 site=origin/ivec2(32,16)+ivec2(tid%4,tid/4);
        surfaceFlow[tid]=texelFetch(relightField,secondGrid+site,0).xyz;
    }
    barrier();
    for(int i=0;i<4;i++){
        ivec2 d=ivec2(i%2,i/2);
        writeRegistered(p+d,exposureColor(p+d,here+d));
    }
}

void resolveScreen(ivec2 p,float transition){
    // A cut can fall anywhere between the inputs, so the nearer one is the
    // likelier match. A tie keeps the first.
    bool showLast=transition==REVEAL_LAST;
#ifdef TIMED
    showLast=showLast || (transition==HOLD_NEAREST && timestamp>.5);
#endif
    for(int i=0;i<4;i++){
        ivec2 q=p+ivec2(i%2,i/2);
        vec3 c;
        if(transition==DISSOLVE)c=dissolveAt(q);
        else c=showLast?texelFetch(last,q,0).rgb:texelFetch(first,q,0).rgb;
        imageStore(result,q,vec4(c,1.));
    }
}
