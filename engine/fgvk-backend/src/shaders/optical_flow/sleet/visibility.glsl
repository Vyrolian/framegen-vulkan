// SPDX-License-Identifier: GPL-3.0-or-later

// A vertex on a silhouette can see two objects. Keep a second motion
// from the surrounding fits so the pixels can resolve the boundary.
shared vec2 alternateOffset[27];
shared vec4 visibilityModel[27];

float motionSimilarity(vec2 delta){
    return 1./(1.+.16*dot(delta,delta));
}

// The 8-4-4 ReLU network predicts an affine visibility function once
// per vertex. Input and colour normalization are folded into the weights.
vec4 visibilityCoefficients(vec4 motion,vec4 support){
    vec4 hidden=vec4(-0.13653104, 0.14998062, -0.0054575605, 0.1622719);
    hidden+=mat4(
        vec4(-0.005451808, 0.0020907023, -0.0037318242, -0.007557533),
        vec4(0.0044716494, -0.00627135, -0.00878857, -0.0017201391),
        vec4(-0.0045531406, -0.010006161, 0.0007389295, 0.0012201201),
        vec4(0.12837328, 0.37883326, 0.4128002, -0.09563595))*motion;
    hidden+=mat4(
        vec4(0.04336462, -0.88313043, 0.056670874, -0.12968098),
        vec4(0.1945545, -0.66617614, 0.19502245, -0.16013806),
        vec4(-0.015640661, 0.22785905, 0.1237071, -0.04548208),
        vec4(0.012608294, 0.04705077, -0.12344885, 0.18868864))*support;
    const mat4 outputWeights=mat4(
        vec4(0.012119039, -0.31543556, 0.15467374, 0.24204533),
        vec4(0.15844218, 0.515858, -0.7428791, -2.597411),
        vec4(-0.17890605, 1.2038468, -1.459589, -2.83905),
        vec4(0.32224783, 0.044334244, 0.07654521, -0.4805587));
    return vec4(0.28838456, 0.0014075795, -0.3357025, -1.0847719)+outputWeights*max(hidden,vec4(0.));
}

void fitVisibility(ivec2 at,int id,vec4 node,float anchor){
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
    vec4 motion=vec4(length(node.xy),length(other),length(node.xy-other),node.w);
    vec4 context=vec4(anchor,2.*abs(node.z-.5),primary,best);
    alternateOffset[id]=other*pixel;
    visibilityModel[id]=best>0.?visibilityCoefficients(motion,context):vec4(0.);
}

// Evaluate the shared model with this pixel's two warp errors and the
// difference between the projections. The correction vanishes at either
// source time. A clamped sample cannot corroborate a second motion.
vec3 resolveMotion(int id,vec2 uv,vec3 projected,float error){
    vec2 offset=alternateOffset[id];
    vec2 l=uv+TO_FIRST(offset),r=uv-TO_LAST(offset);
    vec3 a=textureLod(first,l,0).rgb,b=textureLod(last,r,0).rgb;
    vec3 other=TEMPORAL(a,b);
    float otherError=rgbDistance(a,b);
    float difference=rgbDistance(projected,other);
    float score=dot(visibilityModel[id],vec4(1.,error,otherError,difference));
    // Limit the colour change to the reduction in warp disagreement.
    // A perfect primary match is preserved for every network output.
    float gain=max(error-otherError,0.);
    float weight=difference>0.?min(clamp(score,0.,1.),gain/difference):0.;
    bool inside=all(lessThanEqual(max(abs(l-.5),abs(r-.5)),vec2(.5)));
    return mix(projected,other,inside?TO_FIRST(TO_LAST(weight)):0.);
}
