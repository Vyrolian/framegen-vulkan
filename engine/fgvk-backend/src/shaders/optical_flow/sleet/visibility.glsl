// SPDX-License-Identifier: GPL-3.0-or-later

// A vertex on a silhouette can see two objects. Keep a second motion
// from the surrounding fits so the pixels can resolve the boundary.
#ifndef TIMED
shared float spanWeight[27];
#endif
shared vec2 alternateOffset[27];
shared float alternateSupport[27];
shared vec4 hiddenLo[27],hiddenHi[27];

float motionSimilarity(vec2 delta){
    return 1./(1.+.16*dot(delta,delta));
}

void fitVisibility(ivec2 at,int id,vec4 node,float anchor,bool pan,vec2 marks){
    vec4 neighbors[8];
    float support[8];
    float primary=0.;
    [[unroll]] for(int i=0;i<8;i++){
        int j=i+int(i>=4);
        ivec2 d=ivec2(j%3,j/3)-1;
        ivec2 q=clamp(at+2*d,ivec2(0),ivec2(320,180));
        vec4 v=texelFetch(relightField,q,0);
        primary+=v.w*motionSimilarity(node.xy-v.xy);
        neighbors[i]=v;
        support[i]=v.w;
    }

    // Count each pair once. The winning neighbor needs both support
    // from nearby fits and separation from the motion we already have.
    vec2 other=node.xy;
    float best=0.;
    [[unroll]] for(int i=0;i<8;i++){
        vec4 v=neighbors[i];
        [[unroll]] for(int j=i+1;j<8;j++){
            float s=motionSimilarity(v.xy-neighbors[j].xy);
            support[i]+=s*neighbors[j].w;
            support[j]+=s*v.w;
        }
        float score=support[i]*(1.-motionSimilarity(node.xy-v.xy));
        if(score>best){
            best=score;
            other=v.xy;
        }
    }
#ifndef TIMED
    // Use the wide fit only as a competing trajectory. Keep the
    // primary projection and the existing per-pixel visibility test.
    vec2 p=vec2(at*8);
    vec3 choice=selectSpan(at*8,id,node,anchor,pan);
    if(choice.z>0.){
        vec2 ink=hudAt(p);
        float lock=max(max(marks.x,marks.y),max(ink.x,ink.y));
        choice.z*=1.-smoothstep(.001,.06,lock);
    }
    spanWeight[id]=choice.z;
    if(choice.z>0.){
        other=choice.xy;
        best=spanVotes[id].y;
    }
#endif
    vec4 motion=vec4(length(node.xy),length(other),length(node.xy-other),node.w);
    vec4 context=vec4(anchor,2.*abs(node.z-.5),primary,best);
    alternateOffset[id]=other*pixel;
    alternateSupport[id]=best;

    // The first layer is affine. Share its motion terms and biases across
    // pixels, then add the colour terms before applying the ReLU.
    hiddenLo[id]=vec4(-0.2654683, 0.49986866, -0.31097206, -0.3166039)
        +mat4(
            vec4(-0.0083259903, -0.0025780646, -0.059584938, -0.00020569348),
            vec4(-0.0075230766, 0.0030763822, -0.02266689, -0.0095158881),
            vec4(0.005705792, 0.00043622428, 0.020714689, 0.0003942186),
            vec4(0.5941388, -0.026962578, 0.18839556, 0.36207026))*motion
        +mat4(
            vec4(0.58847642, 0.5699895, 2.3097856, -0.79023457),
            vec4(-0.21730973, -0.39490524, 1.205037, -1.1604505),
            vec4(0.11367846, -0.018685367, 0.041514385, 0.097220033),
            vec4(-0.022734733, 0.18662514, 0.06752222, 0.021982398))*context;
    hiddenHi[id]=vec4(-0.32972288, 0.21376513, 0.27478829, 0.55241692)
        +mat4(
            vec4(-0.010544307, 0.0059208781, -0.00088578265, -0.005243686),
            vec4(-0.010654677, -0.0023614834, -0.0072799614, 0.0041234074),
            vec4(0.01044114, -0.0054214392, -0.058293924, -0.0049615982),
            vec4(0.39662918, 0.28638554, -0.35121146, -0.040585659))*motion
        +mat4(
            vec4(-2.6897402, -0.35534182, 0.13798195, -0.34190425),
            vec4(-1.1470697, 0.7433064, -0.071529083, -0.34142628),
            vec4(0.14382078, 0.036549944, 0.1288074, -0.067170985),
            vec4(0.020601779, -0.091576971, 0.035261512, 0.035296194))*context;
}

// Each pixel can take a different mix of the two motions and the
// unwarped pair. The three colours all use the requested time.
vec3 resolveMotion(int id,vec2 uv,vec3 projected,float error,vec3 mid,float screenError){
    vec2 offset=alternateOffset[id];
    vec2 l=uv+TO_FIRST(offset),r=uv-TO_LAST(offset);
    vec3 a=textureLod(first,l,0).rgb,b=textureLod(last,r,0).rgb;
    vec3 other=TEMPORAL(a,b);

    vec4 errors=vec4(error,rgbDistance(a,b),rgbDistance(projected,other),rgbDistance(projected,mid));
    vec2 screen=vec2(rgbDistance(other,mid),screenError);

    vec4 h0=max(vec4(0.),hiddenLo[id]
        +mat4(
            vec4(-2.0917437, 1.6727496, 0.49242392, -0.13231961),
            vec4(2.0549719, -5.2115059, 0.49787238, 1.1955875),
            vec4(0.75296301, -5.1406145, 0.59666002, 1.7375081),
            vec4(-3.5961914, 0.8458724, -3.1790407, 2.0385401))*errors
        +mat2x4(
            vec4(-0.72630799, -0.69977027, 0.82452935, 0.31110698),
            vec4(-1.1758851, 0.29426941, -11.222458, -0.2244606))*screen);
    vec4 h1=max(vec4(0.),hiddenHi[id]
        +mat4(
            vec4(-5.2041454, -1.4079998, 3.1340017, 2.0965836),
            vec4(1.9738131, 2.4745409, -5.3711963, -0.17686957),
            vec4(0.05340106, 1.2195107, -7.6027694, -0.39110968),
            vec4(0.8153488, -3.523026, -1.3824652, -3.7129374))*errors
        +mat2x4(
            vec4(-1.9064173, 0.42429629, 0.21539845, -0.87960178),
            vec4(0.34123933, 0.67041445, -0.11312101, -1.7645082))*screen);

    float alternate=0.26510921
        +dot(h0,vec4(-0.3282924, 0.52441007, 0.0034841232, -0.12267686))
        +dot(h1,vec4(-0.73351425, -0.12061965, 1.295235, 0.24869962));
    float stationary=0.12452956
        +dot(h0,vec4(0.22021747, -0.13685197, 2.63553, -0.10472258))
        +dot(h1,vec4(-0.27564022, 0.093547381, 0.019497735, 0.30227861));

    // A moving background can disagree across a stationary stroke. Give
    // the screen pair only the improvement it makes over the primary.
    // Both corrections vanish on a perfect primary match.
    bool inside=all(lessThanEqual(max(abs(l-.5),abs(r-.5)),vec2(.5)));
    float cap=inside && alternateSupport[id]>0. && errors.z>0.
        ? clamp((error-.5*errors.y)/errors.z,0.,1.) : 0.;
    float move=min(clamp(alternate,0.,1.),cap);
#ifndef TIMED
    // Both limits are zero on an exact primary match. Increasing the
    // alternate weight can never exceed the original colour budget.
    move=mix(move,cap,spanWeight[id]);
#endif
    float hold=errors.w>0. ? min(clamp(stationary,0.,1.),max(error-screenError,0.)/errors.w) : 0.;
    vec3 target=mix(mix(projected,other,move),mid,hold);
    return mix(projected,target,TO_FIRST(TO_LAST(1.)));
}
