// SPDX-License-Identifier: GPL-3.0-or-later

// Build the shared camera, foreground and text grids for one 64x16 tile.
// loadMotion publishes all three before the pixel loop begins.

// Evaluate a shared continuous camera field for both projected images.
shared vec4 pools[85],rays[85];
shared vec2 supports[85];
shared float sourceVisibility[85];
shared vec4 label[2];
vec3 layerAt(vec2 pos){
    vec2 grid=clamp(pos/8.,vec2(0.),vec2(320.,180.));
    return textureLod(sampler2D(relightTexture,linearEdge),(grid+(vec2(secondGrid)+.5))/vec2(642,181),0).yzw;
}
// Test whether a projected source belongs to a different trajectory.
// Invert each foreground candidate at the source, then verify its
// velocity at the resulting location in the requested frame.
float occludes(vec2 src,vec2 span,float scale){
    float best=0.;
    for(int k=0;k<3;k++){
        vec2 pos=src-span*(.1+.25*float(k));
        vec3 field=layerAt(pos);
        if(field.z<.04)continue;
        vec2 v=field.xy/field.z;
        vec3 target=layerAt(src-scale*v);
        float err=length(target.xy-v*target.z);
        float support=target.z*(1.-smoothstep(4.,14.,err));
#ifdef TIMED
        // The primary warp can follow the tracked surface itself.
        // Only a competing trajectory can invalidate its observation.
        float separation=length(scale*v-span)/max(abs(scale),.001);
        support*=smoothstep(8.,24.,separation);
#endif
        best=max(best,support);
    }
    return smoothstep(.08,.72,best);
}

// Keep the signed time and displacement together for each source.
// A positive first-minus-last difference favours the last input.
vec2 sourceOcclusion(vec2 start,vec2 end,vec2 flow){
    return vec2(occludes(start,TO_FIRST(flow),TO_FIRST(1.)),
                occludes(end,-TO_LAST(flow),-TO_LAST(1.)));
}

vec4 cameraProposal(vec2 loc,out vec2 confidence,out float clear){
    clear=1.;
    confidence=vec2(0.);
    vec4 field=sceneAt(loc);
    float speed=length(field.xy);
    if(speed<=12.)return vec4(0.);
    float area=areaAt(loc);
    if(area<=0. && speed<=68.)return vec4(0.);
    vec2 e=outputSize*.5;
    // Limit border recovery to one projected displacement plus a
    // bounded margin. Scaling the margin indefinitely copies slow
    // foreground into the interior during a fast camera sweep.
    float reach=min(2.83,1.+320./speed);
    vec2 l=e-abs(loc+TO_FIRST(field.xy)*reach-e),r=e-abs(loc-TO_LAST(field.xy)*reach-e);
    float edge=smoothstep(0.,84.,min(r.x,r.y))-smoothstep(0.,84.,min(l.x,l.y));
    vec4 regional=textureLod(competingMotion,(clamp(loc*extent*pixel/8.,vec2(.5),extent/8.-.5)+vec2(regionalOrigin))/extent,0);
    float sweep=dot(sceneAt(loc+vec2(128.,0.)).xy+sceneAt(loc-vec2(128.,0.)).xy,field.xy)*.5/speed;
    float home=smoothstep(12.,38.,min(speed,sweep))*area;
    vec2 m=mix(field.xy,regional.xy,regional.z*mix(1.-abs(edge),smoothstep(55.,88.,speed),home));
#ifndef TIMED
    if(abs(edge)>.5 && texelFetch(competingMotion,ivec2(extent)-1,0).x==PAN)m=rimMotion(loc,m);
#endif
    vec2 start=loc+TO_FIRST(m),end=loc-TO_LAST(m);
    vec4 a=sceneAt(start),b=sceneAt(end);
    float ca=max(a.z,a.w),cb=max(b.z,b.w);
    float near=field.w;
    for(int i=0;i<4;i++)near=max(near,sceneAt(loc+(i<2?vec2(22,0):vec2(0,22))*(i%2==0?1.:-1.)).w);
    float detail=max(ca,cb)*(1.-smoothstep(.06,.61,near))*(1.-smoothstep(.3,.72,min(ca,cb)));
    float fill=smoothstep(68.,115.,speed)*max(abs(edge),smoothstep(.14,.66,detail));
    float side=abs(edge)>.5 ? float(edge>0.) : float(ca>cb);
    fill*=1.-smoothstep(.01,.45,mix(a.z,b.z,side));
    fill*=1.-.65*smoothstep(.12,.98,field.z);
    if(fill+home<=0.)return vec4(0.);
    vec4 sa=screenEvidence(start),sb=screenEvidence(end);
    float wa,wb;
    if(home>0.){
        wa=sourceTrust(start*pixel,sa);wb=sourceTrust(end*pixel,sb);
    }else{
        wa=float(all(lessThan(abs(start-e),e-1.)))*(1.-smoothstep(.03,.38,sa.y));
        wb=float(all(lessThan(abs(end-e),e-1.)))*(1.-smoothstep(.03,.38,sb.y));
    }
    // Keep source choice on disocclusions. Redirect contaminated projections
    // when an independent clean source exists. Never average displacements.
    float reliable=smoothstep(.001,.28,wa+wb);
    float available=mix(wa,wb,side);
    float w=mix(side,wb/max(wa+wb,.00001),max(smoothstep(0.,.05,home),1.-smoothstep(.001,.16,available)));
    vec2 blocked=sourceOcclusion(start,end,m);
    // Invalid background observations lose authority over the warp.
    // The independent screen coverage test below still owns the HUD.
    float choose=foregroundAt(start)-foregroundAt(end);
    w=mix(w,step(0.,choose),abs(choose)*(choose>0.?wb:wa));
    clear=1.-mix(blocked.x,blocked.y,w);
    confidence=vec2(home,reliable);
    return vec4(m*pixel,visibilityAtTime(w),fill);
}

// Accumulate evidence for a moving layer around shared lattice vertices.
shared float cluster[10];
// A 5x2 grid of overlapping 10x10 neighborhoods needs only
// 14x11 distinct votes. Carry out the sum in the original order.
shared float clusterVotes[14*11];
float clusterAt(ivec2 local){
    float total=0.;
    for(int y=0;y<10;y++){
        [[unroll]] for(int x=0;x<10;x++){
            vec2 d=vec2(x,y)-4.5;
            total+=clusterVotes[(local.y+y)*14+local.x+x]*max(0.,1.-dot(d,d)*.04);
        }
    }
    return total;
}
// Measure independent motion around each camera projection. The atlas
// stores signed evidence, including negative votes for stationary UI.
#ifdef TIMED
float movingMass(vec2 loc,out float support){
    support=0.;
#else
float movingMass(vec2 loc){
#endif
    vec2 g=loc/16.-.5;
    ivec2 origin=ivec2(floor(g));
    vec2 t=fract(g);
    float sum=0.;
    for(int k=0;k<4;k++){
        ivec2 corner=ivec2(k%2,k/2);
        ivec2 c=clamp(origin+corner,ivec2(0),ivec2(159,89));
        vec4 item=texelFetch(competingMotion,secondarySite(c),0);
        vec2 w=mix(1.-t,t,vec2(corner));
#ifdef TIMED
        // The slow footprint includes stationary screen content. Check
        // for independent local motion using secondLayer's speed range.
        // Velocity is stored premultiplied by confidence.
        float dynamic=smoothstep(.4*item.z,1.4*item.z+.00001,length(item.xy));
        support+=item.z*dynamic*w.x*w.y;
#endif
        sum+=max(0.,item.w)*w.x*w.y;
    }
    return smoothstep(.02,.10,sum);
}
// The regional motion accounts for parallax. When one ray falls on a
// moving object, the other view can reveal the scene behind it.
shared vec4 clearRay[85];
shared float rayMass[85];
vec4 visibleAt(vec2 loc){
    vec2 grid=clamp(loc*extent*pixel/8.,vec2(.5),extent/8.-.5);
    vec4 fit=textureLod(competingMotion,(grid+vec2(regionalOrigin))/extent,0);
    vec2 cam=fit.xy;
    float valid=smoothstep(.35,.8,fit.z)*smoothstep(20.,48.,length(cam));
    if(valid<=0.)return vec4(0.);
    vec2 a=loc+TO_FIRST(cam),b=loc-TO_LAST(cam);
    vec2 edge=min(min(a,outputSize-a),min(b,outputSize-b));
    valid*=smoothstep(0.,8.,min(edge.x,edge.y));
#ifndef TIMED
    float w=(movingMass(a)-movingMass(b))*valid;
#else
    float left,right;
    float w=(movingMass(a,left)-movingMass(b,right))*valid;
    // A slowly moving occluder can have no independent velocity vote.
    // Compare the slow-surface support at both camera projections.
    float slowA=sceneAt(a).w,slowB=sceneAt(b).w;
    float slowHere=sceneAt(loc).w;
    float amount=clamp(2.*abs(2.*timestamp-1.),0.,1.);
    float obscured=clamp(2.*(slowA-slowB),-1.,1.);
    float protect=smoothstep(.04,.40,slowHere);
    float extra=obscured*valid*(1.-protect);
    w=mix(w,abs(extra)>abs(w)?extra:w,amount);
    // Resolve the visibility of the slower layer first. A background
    // sample which is already hidden cannot dispute a clear ray.
    if(abs(w)>.0001){
        float scale=w>0.?-TO_LAST(1.):TO_FIRST(1.);
        float tracked=occludes(loc+scale*cam,scale*cam,scale);
        float nearA=slowA*smoothstep(.02,.10,left);
        float nearB=slowB*smoothstep(.02,.10,right);
        float nearOcclusion=smoothstep(.04,.40,sign(w)*(nearA-nearB));
        w*=1.-tracked*(1.-nearOcclusion);
    }
#endif
    // A geometrically clear projection can still land on the HUD.
    // Reuse the same source visibility test as the camera fill.
    if(abs(w)>.0001){
        vec2 at=w>0.?b:a;
        w*=sourceTrust(at*pixel,screenEvidence(at));
        // Agreed primary samples already explain this surface. Resolve
        // their support on the same lattice as the alternative ray.
        vec2 uv=loc*pixel;
        vec2 primary=2.*textureLod(denseMotion,uv,0).xy*pixel;
#ifdef TIMED
        primary=2.*textureLod(denseMotion,uv+(2.*timestamp-1.)*primary,0).xy*pixel;
#endif
        float error=0.;
        for(int j=0;j<4;j++){
            vec2 p=uv+(vec2(j%2,j/2)-.5)*2.*pixel;
            vec3 l=textureLod(first,p+TO_FIRST(primary),0).rgb;
            vec3 r=textureLod(last,p-TO_LAST(primary),0).rgb;
            error+=min(.14,rgbDistance(l,r));
        }
        w*=smoothstep(.02,.09,error*.25);
    }
    return vec4(cam*pixel,max(w,0.),max(-w,0.));
}

// Compare a foreground track with the camera at the same two source
// positions. Both fits use the centre and the four axial neighbours.
vec2 layerErrors(vec2 pos,vec2 velocity,vec2 camera){
    vec2 l=pos+TO_FIRST(velocity),r=pos-TO_LAST(velocity);
    vec3 a=textureLod(first,l*pixel,0).rgb,b=textureLod(last,r*pixel,0).rgb;
    float da=rgbDistance(a,textureLod(last,(l-2.*camera)*pixel,0).rgb);
    float db=rgbDistance(b,textureLod(first,(r+2.*camera)*pixel,0).rgb);
    return vec2(min(da,db),rgbDistance(a,b));
}

vec2 crossOffset(int i,float radius){
    if(i==0)return vec2(0.);
    vec2 axis=i<=2?vec2(radius,0.):vec2(0.,radius);
    return axis*(i%2==0?1.:-1.);
}

// Reconstruct one motion sample for each 4-pixel lattice vertex. The
// three channels stay premultiplied through spatial interpolation.
// Resolve the foreground footprint on the same continuous lattice as
// the camera. A mark blocking a source can invalidate the color test.
// Select the cleaner observation at native resolution in that case.
shared vec4 residual[85];
vec4 findLayer(vec2 pos){
    vec2 cam=sceneAt(pos).xy;
    vec3 field=layerAt(pos);
    float strength=field.z;
    if(strength<.001)return vec4(0.);
    vec2 v=field.xy/strength;
    vec2 errors=vec2(0.);
    for(int j=0;j<5;j++)
        errors+=layerErrors(pos+crossOffset(j,3.),v,cam);
    float match=smoothstep(-.27,.13,errors.x-errors.y);
    float hud=max(screenEvidence(pos+TO_FIRST(v)).y,screenEvidence(pos-TO_LAST(v)).y);
    match=max(match,smoothstep(.02,.2,hud)*strength);
    return vec4(v*strength,strength,strength*match);
}

shared vec4 independentMotion[85];
vec3 slowField(vec2 loc){
    vec2 x=loc/16.;
    ivec2 center=ivec2(floor(x));
    vec2 t=fract(x)-.5;
    vec3 v=vec3(0.);
    float mass=0.;
    for(int j=-2;j<=2;j++)for(int i=-2;i<=2;i++){
        ivec2 c=clamp(center+ivec2(i,j),ivec2(0),ivec2(159,89));
        vec3 item=texelFetch(competingMotion,secondarySite(c),0).xyz;
        vec2 d=vec2(i,j)-t;
        float falloff=max(0.,1.-dot(d,d)*.16);
        float w=falloff*falloff*falloff;
        mass+=w;
        v+=item*w;
    }
    return v/mass;
}
vec4 observe(vec2 pos){
    vec3 field=slowField(pos);
    if(field.z<.001)return vec4(field,0.);
    vec2 velocity=field.xy/field.z;
#ifdef TIMED
    field=slowField(pos+(2.*timestamp-1.)*velocity);
    if(field.z<.001)return vec4(field,0.);
    velocity=field.xy/field.z;
#endif
    vec2 motion=sceneAt(pos).xy;
    float support=0.;
    for(int i=0;i<5;i++){
        vec2 errors=layerErrors(pos+crossOffset(i,2.),velocity,motion);
        float odds=(errors.x+.025)/(.025+errors.y);
        support+=max(smoothstep(.35,1.42,odds),smoothstep(.085,.20,errors.x));
    }
    return vec4(field,support*.2);
}

// Each 64x16 workgroup shares a 9x3 grid of fitted translations.
// Adjacent cells project through the same vertices on their common edge.
shared float smallMark[27];
shared vec4 nodes[27],hudBackground[27];
shared float slowCoverage[27];
shared float anchorWeight[27];
shared float vertexSpeed[27];
#ifdef TIMED
shared float visibilityDelta[27];
#endif

// Where repeated coloured strokes cover a moving scene, the pixel at
// either projected position may carry a different letter. Estimate the
// background from nearby pairs, favouring those that agree after motion.
// Premultiply so that vertices without support never darken the result.
vec4 estimateHudBackground(vec2 pos,vec2 l,vec2 r,float speed,vec2 marks){
    if(speed<=4.)return vec4(0.);
    float local=smoothstep(0.,.6,hudAt(pos).x+marks.x+marks.y);
    if(local==0.)return vec4(0.);

    // Cap each row so an isolated health bar cannot hold nearby scenery.
    // Exclude off-screen taps instead of counting the edge repeatedly.
    float total=0.;
    for(int j=-5;j<=5;j++){
        float row=0.;
        for(int i=-2;i<=2;i++){
            vec2 pt=pos+vec2(64.*i,24.*j);
            if(all(lessThanEqual(abs(pt*pixel-.5),.5-pixel)))
                row+=textureLod(competingMotion,lineUV(HUD_ORIGIN,pt),0).y;
        }
        total+=min(row,1.8);
    }
    float area=local*smoothstep(4.,13.,speed)*smoothstep(8.,12.,total);
    if(area==0.)return vec4(0.);
    vec3 sum=vec3(0.);
    float mass=0.;
    for(int i=0;i<9;i++){
        vec2 off=vec2(i%3-1,i/3-1)*3.;
        vec3 a=textureLod(first,(l+off)*pixel,0).rgb;
        vec3 b=textureLod(last,(r+off)*pixel,0).rgb;
        float err=rgbDistance(a,b);
        float weight=1./(.0036+err*err);
        sum+=weight*TEMPORAL(a,b);
        mass+=weight;
    }
    return vec4(sum*(area/mass),area);
}

vec4 hudBackgroundAt(vec2 grid){
    int n=int(grid.x)+9*int(grid.y);
    vec2 h=fract(grid);
    return mix(mix(hudBackground[n],hudBackground[n+1],h.x),
               mix(hudBackground[n+9],hudBackground[n+10],h.x),h.y);
}

// Resolve both kinds of occlusion at the same projected positions.
// The slow footprint weakens the anchor at the silhouette. A competing
// trajectory can then redirect the timed blend towards the clearer image.
void loadVertex(ivec2 q,int id,bool pan){
    ivec2 at=q/8;
    vec4 node=texelFetch(relightField,at,0);
    float anchor=texelFetch(relightField,at+secondGrid,0).x;
#ifndef TIMED
    // During a pan, two unrelated edges can match in the reverse
    // direction. Only use the surround if it agrees internally and
    // no neighbouring fit supports this trajectory.
    if(pan && reversal[id].z>0. && spanError[id].x>.04 && anchor<.1 && hudAt(vec2(q)).x<.01){
        node.xy=reversal[id].xy;
        node.w*=.65;
    }
#endif
    vec2 flow=node.xy;
    float speed=length(flow);
    float slow=0.;
#ifdef TIMED
    float visibility=0.;
#endif
    if(pan && speed<12.){
        // A scrolling panel can lack the texture needed by foregroundAt.
        // Count broad screen agreement, discounting persistent strokes
        // so a row of icons leaves the scenery between them in motion.
        float support=0.;
        for(int j=0;j<25;j++){
            vec2 offset=vec2(j%5-2,j/5-2)*32.;
            vec4 evidence=screenEvidence(vec2(q)+offset);
            support+=evidence.w-1.5*evidence.y;
        }
        float panel=smoothstep(2.,4.,support);
        slow=(1.-smoothstep(3.,12.,speed))*max(panel,foregroundAt(vec2(q)));
    }
    vec2 l=vec2(q)+TO_FIRST(flow),r=vec2(q)-TO_LAST(flow);
    if(pan && speed>12.){
        vec2 camera=sceneAt(vec2(q)).xy;
        float mismatch=length(flow-camera)/max(1.,length(camera));
        float background=1.-smoothstep(.18,.55,mismatch);
        float delta=(foregroundAt(l)-foregroundAt(r))*background;
        anchor*=1.-abs(delta);
        vec2 target=delta>0.?r:l;
        if(abs(delta)>.001 && all(lessThanEqual(abs(target*pixel-.5),.5-pixel))){
            float clear=1.-smoothstep(.15,.55,screenEvidence(target).y);
            node.z=mix(node.z,step(0.,delta),abs(delta)*clear);
        }
#ifdef TIMED
        vec2 blocked=sourceOcclusion(l,r,flow);
        visibility=blocked.x-blocked.y;
        if(abs(visibility)>.001){
            vec2 source=visibility>0.?r:l;
            visibility*=sourceTrust(source*pixel,screenEvidence(source));
        }
#endif
    }
    // A moving sample can carry a second copy of stationary lettering.
    // Favour the clearer source. Equal coverage leaves visibility alone.
    // Both channels use the same two samples. The second only
    // enables a pixel check and cannot change visibility on its own.
    vec2 start=hudAt(l),end=hudAt(r);
    vec2 marks=vec2(start.x,end.x);
    smallMark[id]=max(start.y,end.y);
    hudBackground[id]=estimateHudBackground(vec2(q),l,r,speed,marks);
    vec2 ink=smoothstep(vec2(.5),vec2(2.5),marks);
    float bias=(ink.x-ink.y)*hudWeight();
    node.z=mix(node.z,step(0.,bias),abs(bias));
    // Publish only the final values. Projection uses normalized offsets
    // and a confidence weight, while the tests above use pixel units.
    nodes[id]=vec4(flow*pixel,node.z,.05+node.w*node.w);
    vertexSpeed[id]=speed;
    slowCoverage[id]=slow;
    anchorWeight[id]=anchor;
    fitVisibility(at,id,node,anchor,pan,marks);
#ifdef TIMED
    visibilityDelta[id]=visibility;
#endif
}

// Measure temporal agreement on an overlapping footprint. Regions of
// stationary detail stay in screen space through their flat interiors.
shared float stationary[85];
float persistence(vec2 loc){
    vec3 mean=vec3(0.),sq=vec3(0.);
    float residual=0.;
    for(int i=0;i<9;i++){
        vec2 uv=(loc+(vec2(i%3,i/3)-1.)*4.)*pixel;
        vec3 a=textureLod(first,uv,0).rgb,b=textureLod(last,uv,0).rgb;
        mean+=a; sq+=a*a;
        residual+=min(.12,rgbDistance(a,b));
    }
    float energy=dot(max(vec3(0.),sq-mean*mean/9.),vec3(1./27.));
    float textureScore=smoothstep(.00008,.0015,energy);
    float rms=sqrt(max(.0,energy));
    return (1.-smoothstep(.022,.067,residual/9.-.20*rms))*textureScore;
}

// One subgroup fits the label motion for each 32x16 half of the tile.
// A pan moves the search origin and permits a small scale change.
// The stationary search uses tighter votes and honors screen locks.
vec4 fitLabel(ivec2 at,bool pan){
    int rank=int(gl_SubgroupInvocationID);
    vec2 mid=vec2(at*ivec2(32,16))+vec2(16,8);
    ivec2 q=at+ivec2(rank%7,rank/7)-ivec2(3,1);
    vec2 cam=vec2(0.);
    if(pan){
        cam=sceneAt(mid).xy;
        q=ivec2(floor((mid+TO_FIRST(.5*cam))/vec2(32,16)+vec2(.5,0.)))+ivec2(rank%10-5,rank/10-1);
    }
    vec4 v=vec4(0.);
    if(rank<(pan?30:21) && all(greaterThanEqual(q,ivec2(0))) && all(lessThan(q,ivec2(80,90))))
        v=texelFetch(competingMotion,labelOrigin(ivec2(extent))+q,0);
    if(pan){
        vec2 d=(vec2(q)+.5)*vec2(32,16)-TO_FIRST(v.xy)-mid;
        // A fast camera warp can carry lettering beyond the label fit.
        // Extend strong stroke matches by at most two tiles, limited
        // by the excess camera travel and the gap between the tracks.
        float extra=clamp(min(abs(cam.x)-100.,abs(cam.x-v.x)),0.,64.);
        float distanceX=abs(d.x)-extra*smoothstep(.65,.84,v.w);
        v.z*=(1.-smoothstep(100.,180.,distanceX))*(1.-smoothstep(26.,39.,abs(d.y)));
        if(subgroupMax(v.z)<.25)return vec4(0.);
        float votes=0.;
        for(int i=0;i<32;i++){
            vec4 r=subgroupShuffle(v,uint(i));
            vec2 e=v.xy-r.xy;
            votes+=r.z*(1.-smoothstep(.2,17.,dot(e,e)));
        }
        float support=v.z*(votes-.4*v.z);
        float best=subgroupMax(support);
        int k=subgroupMin(best==support?rank:32);
        vec2 mode=subgroupShuffle(v.xy,uint(k));
        float w=v.z*(1.-smoothstep(1.5,4.,length(v.xy-mode)));
        float mass=max(.01,subgroupAdd(w));
        vec2 avg=subgroupAdd(w*v.xy)/mass;
        float dx=subgroupAdd(w*d.x)/mass;
        float xx=d.x-dx;
        float slope=clamp(subgroupAdd(w*xx*(v.x-avg.x))/(subgroupAdd(w*xx*xx)+180.),-.035,.035);
        return vec4(avg-vec2(dx*slope,0.),smoothstep(1.25,2.05,best),slope);
    }
    if(subgroupMax(v.z)<.4)return vec4(0.);
    float count=0.;
    int locked=subgroupAdd(int(v.w<0.));
    for(int i=0;i<21;i++){
        vec4 r=subgroupShuffle(v,uint(i));
        vec2 e=v.xy-r.xy;
        float d=dot(e,e);
        count+=r.z*(d<.04 ? 1. : d<=.5 ? .58 : 0.);
    }
    if(v.z<.4)count=0.;
    float high=subgroupMax(count);
    int best=subgroupMin(count==high?rank:32);
    float home=subgroupShuffle(v.w,10u);
    return vec4(subgroupShuffle(v.xy,uint(best)),(home<0.||locked>=3)?0.:smoothstep(.95,2.4,high),0.);
}

float coherentWeight(vec2 v,float w,out float best){
    int k=int(gl_SubgroupInvocationID);
    // Choose a mode before averaging. Opposite motions must not cancel.
    float votes=0.;
    for(int i=0;i<32;i++){
        vec3 other=subgroupShuffle(vec3(v,w),uint(i));
        votes+=other.z*(1.-smoothstep(1.,7.,length(v-other.xy)));
    }
    best=subgroupMax(w*votes);
    int leader=subgroupMin(w*votes==best?k:32);
    vec2 mode=subgroupShuffle(v,uint(leader));
    w*=1.-smoothstep(2.,7.,length(mode-v));
    return w;
}

// A long block of stationary text can hide the same background edge
// from several consecutive motion cells. Interpolate the surrounding
// motion and edge direction on a coarser grid, weighted by confidence.
shared vec4 backdropGrid[4];
vec4 estimateBackdrop(vec2 loc){
    int k=int(gl_SubgroupInvocationID);
    vec2 d=vec2(k%8,k/8)-vec2(3.5,1.5);
    // Count adjacent coloured runs. Isolated icons and short prompts
    // should never establish a separate motion for the entire region.
    float line=0.;
    for(int i=0;i<6;i++){
        vec2 pt=loc+d*vec2(32.,48.)+vec2(0.,float(i)*8.-20.);
        float vote=textureLod(competingMotion,lineUV(HUD_ORIGIN,pt),0).y;
        if(any(greaterThan(abs(pt*pixel-.5),vec2(.5))))vote=0.;
        float adjacent=subgroupShuffle(vote,uint(min(k+1,31)));
        if((k&7)!=7)line+=smoothstep(.95,1.75,min(vote,adjacent));
    }
    float count=subgroupAdd(line);
    if(count<=12.)return vec4(0.);
    vec2 p=loc+d*vec2(44.,96.);
    vec2 v=texelFetch(relightField,clamp(ivec2(p/8.),ivec2(0),ivec2(320,180)),0).xy;
    float w=smoothstep(14.,26.,abs(v.x))*(1.-smoothstep(8.,24.,abs(v.y)));
    if(any(greaterThan(abs(p*pixel-.5),vec2(.5))))w=0.;
    if(subgroupAdd(w)<3.)return vec4(0.);
    float best;
    w=coherentWeight(v,w,best);
    vec2 flow=subgroupAdd(v*w)/max(.01,subgroupAdd(w));
    float gain=smoothstep(2.,6.,best)*smoothstep(12.,20.,count);
    if(gain<=0.)return vec4(0.);
    // Look through the text only if the two displaced dark surfaces
    // agree at multiple sites. This protects unrelated moving objects.
    float evidence=0.;
    vec2 slope=vec2(0.);
    for(int i=0;i<3;i++){
        vec2 mid=loc+d*vec2(20.,32.)+vec2(0,float(i-1)*8.);
        vec2 a=(mid+flow)*pixel;
        vec2 b=(mid-flow)*pixel;
        vec3 m=textureLod(first,a,0).rgb;
        vec3 n=textureLod(last,b,0).rgb;
        float agree=1.-smoothstep(.02,.08,rgbDistance(m,n));
        float clear=1.-smoothstep(.22,.44,max(m.g,n.g));
        float valid=agree*clear;
        // Estimate the horizontal drift of vertical edges per row.
        // Weight the two inputs equally so reversing time keeps the fit.
        vec2 dx=vec2(4.,0.)*pixel;
        float x=textureLod(first,a+dx,0).g-textureLod(first,a-dx,0).g
               +textureLod(last,b+dx,0).g-textureLod(last,b-dx,0).g;
        float y=textureLod(first,a+dx.yx,0).g-textureLod(first,a-dx.yx,0).g
               +textureLod(last,b+dx.yx,0).g-textureLod(last,b-dx.yx,0).g;
        slope+=valid*x*vec2(-y,x);
        evidence+=valid;
    }
    float locked=subgroupAdd(evidence);
    slope=subgroupAdd(slope);
    float drift=clamp(slope.x/(.01+slope.y),-.5,.5);
    gain*=smoothstep(16.,35.,locked);
    return vec4(flow,drift,1.)*gain;
}

// Cover the 64x16 tile and the reach of recoverCrossing with 12x26
// HUD runs. Out-of-bounds runs cannot vote, even at the screen edge.
shared vec4 crossing[8];
shared vec4 trajectory;
shared vec2 crossingCenter;
void findCrossing(ivec2 origin){
    int lane=int(gl_LocalInvocationIndex);
    ivec2 at=ivec2(0);
    float v=0.;
    for(int i=lane;i<12*26;i+=256){
        ivec2 cell=origin/ivec2(32,8)+ivec2(i%12-5,i/12-12);
        if(any(lessThan(cell,ivec2(0))) || any(greaterThanEqual(cell,ivec2(80,180))))continue;
        float value=texelFetch(competingMotion,HUD_ORIGIN+cell,0).w;
        if(abs(value)>abs(v)){at=cell;v=value;}
    }
    float top=subgroupMax(abs(v));
    if(lane==subgroupMin(top==abs(v)?lane:256))
        crossing[gl_SubgroupID]=vec4(at*ivec2(32,8)+ivec2(16,4),v,top);
}

// Sample the fitted motions surrounding the strongest crossing.
// A thin line behind text can lose its motion over several grid cells.
vec4 crossingMotion(out vec2 center){
    int k=int(gl_SubgroupInvocationID);
    vec4 item=crossing[k%8];
    float score=subgroupMax(item.w);
    vec4 seed=subgroupShuffle(item,uint(subgroupMin(score==item.w?k:32)));
    center=seed.xy;
    if(score<=.06)return vec4(0.);
    vec2 d=vec2(k%8,k/8)-vec2(3.5,1.5);
    vec2 p=seed.xy+d*vec2(34.,24.);
    vec2 v=texelFetch(relightField,clamp(ivec2(round(p/8.)),ivec2(0),ivec2(320,180)),0).xy;
    bool inside=all(lessThan(abs(p*pixel-.5),vec2(.5)));
    // Text alone cannot justify replacing the warp. Require several
    // large light changes across the surrounding scene as well.
    float a=textureLod(first,p*pixel,0).g;
    float b=textureLod(last,p*pixel,0).g;
    float contrast=subgroupAdd(inside?smoothstep(.35,.55,abs(a-b)):0.);
    if(contrast<=2.)return vec4(0.);
    float w=inside?smoothstep(10.,21.,length(v)):0.;
    if(subgroupAdd(w)<3.)return vec4(0.);
    float best;
    w=coherentWeight(v,w,best);
    // Prefer the ray on the side where motion is still coherent. If
    // both sides support it, infer the exposed side from the change in
    // brightness. Swapping the images reverses both votes.
    float mass=max(.01,subgroupAdd(w));
    vec2 flow=subgroupAdd(v*w)/mass;
    float side=subgroupAdd(sign(dot(v,p-seed.xy))*w)/mass;
    float source=abs(side)>.28?step(side,0.):step(seed.z,0.);
    float support=smoothstep(3.,7.,best)*smoothstep(2.,4.,contrast);
    return vec4(flow,source,support*smoothstep(.06,.105,score));
}

void loadLabels(ivec2 origin,bool pan){
    if(gl_SubgroupID<2u){
        int tile=int(gl_SubgroupID);
        vec4 motion=fitLabel(origin/ivec2(32,16)+ivec2(tile,0),pan);
        if(gl_SubgroupInvocationID==0u)label[tile]=motion;
    }
}

// The scene decision is uniform across the workgroup.
void loadMotion(ivec2 origin,bool pan,bool sweep){
    int lane=int(gl_LocalInvocationIndex);
    loadLabels(origin,pan);
    if(!pan && gl_SubgroupID<4u){
        int idx=int(gl_SubgroupID);
        vec4 guide=estimateBackdrop(vec2(origin/64+ivec2(idx%2,idx/2))*64.);
        if(gl_SubgroupInvocationID==0u)backdropGrid[idx]=guide;
    }
    // A pan already has a dedicated camera field and visibility tests.
    if(!pan)findCrossing(origin);
#ifndef TIMED
    testSpan(origin,int(gl_SubgroupID*gl_SubgroupSize+gl_SubgroupInvocationID));
    barrier();
#endif
    // Leave the first two subgroups free for the label fits.
    int vertex=lane-224;
    if(vertex>=0 && vertex<27){
        ivec2 site=origin+ivec2(vertex%9,vertex/9)*8;
        loadVertex(site,vertex,pan);
    }
    if(pan){
        if(lane<14*11){
            ivec2 c=origin/16+ivec2(lane%14,lane/14)-5;
            bool valid=all(greaterThanEqual(c,ivec2(0))) && all(lessThan(c,ivec2(160,90)));
            clusterVotes[lane]=valid?texelFetch(competingMotion,secondarySite(c),0).w:0.;
        }
        barrier();
        if(lane<10)cluster[lane]=clusterAt(ivec2(lane%5,lane/5));
        // The bilinear island test cannot exceed its four corner votes.
        // Skip the entire reconstruction where no cell can contribute.
        barrier();
        if(lane<85){
            float possible=0.;
            for(int i=0;i<10;i++)possible=max(possible,cluster[i]);
            vec2 site=vec2(origin+4*ivec2(lane%17,lane/17));
            independentMotion[lane]=possible>1.25?observe(site):vec4(0.);
        }
    }
    if(sweep && lane<85){
        vec2 loc=vec2(origin+4*ivec2(lane%17,lane/17));
        stationary[lane]=persistence(loc);
        residual[lane]=findLayer(loc);
        clearRay[lane]=visibleAt(loc);
        vec2 weights;
        vec4 ray=cameraProposal(loc,weights,sourceVisibility[lane]);
        // Estimate the missing background only where both views are covered.
        // Neighboring unobstructed rays share a smooth contribution.
        vec4 pool=vec4(0.);
        if(weights.x>0. && weights.y<1.){
            vec2 uv=loc*pixel;
            for(int j=0;j<12;j++){
                vec2 d=(j%4<2?vec2(1.,0.):vec2(0.,1.))*(j%2==0?1.:-1.)*(8.+10.*float(j/4))*pixel;
                vec2 a=uv+TO_FIRST(ray.xy)+d,b=uv-TO_LAST(ray.xy)+d;
                float l=sourceTrust(a,screenEvidence(a*outputSize));
                float r=sourceTrust(b,screenEvidence(b*outputSize));
                float gain=1./(1.+float(j/4));
                pool+=vec4(textureLod(first,a,0).rgb*l+textureLod(last,b,0).rgb*r,l+r)*gain;
            }
        }
        pools[lane]=pool*(1.-weights.y);
        rays[lane]=ray;
        supports[lane]=weights;
        rayMass[lane]=residual[lane].z+weights.x+ray.w+clearRay[lane].z+clearRay[lane].w;
    }
    barrier();
    if(pan)return;
    if(gl_SubgroupID==0u){
        vec2 center;
        vec4 guide=crossingMotion(center);
        if(gl_SubgroupInvocationID==0u){
            trajectory=guide;
            crossingCenter=center;
        }
    }
    barrier();
}
