// SPDX-License-Identifier: GPL-3.0-or-later

// Contrast among matching colours distinguishes a thin moving edge
// from a pair of flat patches that match at many displacements.
vec2 evaluateSlow(vec2 p,vec2 v){
    vec3 mean=vec3(0.);
    float sq=0.,loss=0.,support=0.;
    for(int k=0;k<9;k++){
        vec2 mid=p+vec2(k%3-1,k/3-1)*5.;
        vec3 a=readA(mid+v),b=readC(mid-v);
        float error=rgbDistance(a,b);
        float good=1./(1.+100.*error*error);
        vec3 c=.5*(a+b);
        mean+=good*c;
        sq+=good*dot(c,c);
        support+=good;
        loss+=min(error,.24);
    }
    float spread=max(0.,sq-dot(mean,mean)/support);
    return vec2(spread,loss);
}

float rankSlow(vec2 cost){
    return .38*smoothstep(.0,.42,cost.x)-cost.y;
}

// One subgroup fits a pair of motions per 16x16 tile. Keep the dominant
// fast motion even on pure background tiles. It can project onto a slower
// subject in either endpoint, leaving only the other endpoint visible.
void fitPanLayers(){
    int lane=int(gl_SubgroupInvocationID);
    ivec2 tile=ivec2(gl_WorkGroupID.xy)*ivec2(4,1)+ivec2(gl_SubgroupID,0);
    vec2 p=vec2(tile*16+8);
    vec2 d=vec2(lane%5,lane/5)-2.;
    vec2 offset=lane>=25?vec2((lane-25)%3-1,(lane-25)/3-1)*.33:d;
    vec2 v=denseSeed(p+offset*23.);
    float speed=length(v);
    float peak=subgroupMax(speed);
    float fast=smoothstep(28.,54.,speed);
    float slow=1.-smoothstep(14.,26.,speed);
    float close=subgroupAdd(slow*max(.0,1.-.18*dot(offset,offset)));
    float nearby=subgroupAdd(fast);
    vec4 outSlow=vec4(0.);
    vec4 outFast=vec4(0.);
    if(peak>=42. && nearby>=1.){
        float vote=0.;
        for(int k=0;k<32;k++){
            vec2 gap=v-subgroupShuffle(v,uint(k));
            vote+=1./(1.+.028*dot(gap,gap));
        }
        float best;
        vec2 bg=bestMotion(v,vote*fast*max(.2,1.-.1*dot(offset,offset)),best);
        vec2 diff=bg-v;
        float w=fast/(1.+.05*dot(diff,diff));
        vec3 total=subgroupAdd(vec3(v,1.)*w);
        bg=total.xy/max(.01,total.z);
        outFast=vec4(bg,smoothstep(1.2,5.,best),close);
        // Only search near slow motion votes. Compare a
        // small grid with the dense seeds, then refine at two scales.
        if(close>.3){
            vec2 trial=lane<25?d*3.5:vec2(0.);
            float cost=rankSlow(evaluateSlow(p,trial))-.005*length(trial);
            if(slow>0.){
                float fitted=rankSlow(evaluateSlow(p,v))-.005*speed;
                if(fitted>cost){trial=v;cost=fitted;}
            }
            vec2 fg=bestMotion(trial,cost,best);
            // The last winner brings its own costs along.
            vec4 fitted=vec4(0.);
            for(int j=0;j<2;j++){
                trial=fg+d*(j==0?1.:.4);
                fitted=vec4(trial,evaluateSlow(p,trial));
                fitted=bestMotion(fitted,lane<25?rankSlow(fitted.zw)-.005*length(trial):-10.,best);
                fg=fitted.xy;
            }
            vec2 fit=fitted.zw;
            float confidence=smoothstep(.012,.13,fit.x)*(1.-smoothstep(.20,.98,fit.y));
            outSlow=vec4(fg*confidence,confidence,fit.x);
        }
    }
    if(lane==0){
        // Premultiply offsets so empty cells cannot bias filtered
        // neighbouring foreground velocities towards zero.
        imageStore(outputChoice,nearOrigin+tile,outSlow);
        imageStore(outputChoice,farOrigin+tile,outFast);
    }
}
