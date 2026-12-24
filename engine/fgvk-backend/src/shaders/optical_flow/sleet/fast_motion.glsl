// SPDX-License-Identifier: GPL-3.0-or-later

// Project the four fitted motions separately. Interpolating displacements
// first can sample a third surface between a moving subject and the camera.
void resolveFast(PanelEdge edge,ivec2 origin,vec4 scene){
#ifdef SLEET_PAN_EDGE
    if(scene.x==PAN){
        loadLabels(origin,true);
        barrier();
    }
#endif
  EACH_BLOCK{
#ifdef SLEET_PAN_EDGE
    vec2 backdrop=vec2(0.),rigidShift=vec2(0.);
    vec3 under=vec3(0.);
    float coverage=0.;
    if(scene.x==PAN){
        vec2 local=middle-vec2(origin);
        vec4 rigid=label[int(local.x)/32];
        // Without the full foreground mask, repeated glyphs in a
        // translated image can impersonate a second motion. Require
        // a wide baseline and a clearly separated, moving label.
        vec2 camera=sceneAt(middle).xy;
        float travel=length(camera),speed=length(rigid.xy);
        if(rigid.z>0. && travel>84. && speed>25. && speed<.77*travel){
            rigid.x+=rigid.w*(mod(local.x,32.)-16.);
            rigidShift=rigid.xy*pixel;
            backdrop=camera*pixel;
            under=labelOcclusion(backdrop,rigidShift,rigid.z);
            coverage=rigid.z*labelCoverage(middle*pixel,rigidShift,true);
        }
    }
#endif
#ifdef SLEET_PAN_LAYERS
    PanLayers layers;
    if(isPan(scene))layers=selectPanLayers(middle);
#endif
    ivec2 corner=ivec2(middle)/8;
    vec4 nodes[4];
    vec4 fade,match;
    [[unroll]] for(int j=0;j<4;j++){
        ivec2 site=corner+ivec2(j%2,j/2);
        vec4 v=texelFetch(relightField,site,0);
        nodes[j]=vec4(v.xy*pixel,v.z,.05+v.w*v.w);
        vec4 second=texelFetch(relightField,site+secondGrid,0);
        fade[j]=second.x;
        match[j]=second.y;
    }
#if defined(SLEET_PAN_LAYERS) && defined(SLEET_PAN_EDGE)
    // The two-layer blend compares both sources. A strip recovered from the row's motion has only one.
    bool oneSource=isPan(scene) && sceneAt(middle).w>.5 && any(lessThan(fade,vec4(0.)));
#else
    const bool oneSource=false;
#endif
    // Each 2x2 block shares its vertices. Reuse the registers across
    // pixels while keeping the four pairs of texture reads independent.
    [[dont_unroll]] for(int k=0;k<4;k++){
        ivec2 q=blockPixel(k);
        if(skipPixel(q))continue;
        vec2 at=place(q),uv=at*pixel;
        vec2 h=clamp(at*.125-vec2(corner),0.,1.);
        vec3 a=texelFetch(first,q,0).rgb,b=texelFetch(last,q,0).rgb;
        vec3 mid=TEMPORAL(a,b);
        vec3 color=vec3(0.);
        float mass=0.,disagreement=0.;
        [[unroll]] for(int j=0;j<4;j++){
            vec4 v=nodes[j];
            vec2 l=uv+TO_FIRST(v.xy),r=uv-TO_LAST(v.xy);
            vec3 u=textureLod(first,l,0).rgb,w=textureLod(last,r,0).rgb;
#ifdef SLEET_PAN_EDGE
            // A single-source camera projection has no second sample
            // to score. Exclude that comparison from the hold test.
            float error=fade[j]<0. ? 0. : rgbDistance(u,w);
            float anchor=max(0.,fade[j]);
#else
            float error=rgbDistance(u,w);
            float anchor=fade[j];
#endif
            vec2 d=abs(h-vec2(j%2,j/2));
            float weight=(1.-d.x)*(1.-d.y)*v.w*(.2+match[j])/(.07+error);
            float t=borderVisibility(v.z,any(greaterThan(abs(l-.5),vec2(.5))),
                                         any(greaterThan(abs(r-.5),vec2(.5))));
            color+=mix(mix(u,w,t),mid,anchor)*weight;
            mass+=weight;
            disagreement+=error*weight;
        }
        color/=mass;
#ifdef SLEET_PAN_EDGE
        // Neighbouring rows of a recovered strip move at different speeds. Separate projections would mix offset
        // copies of the same source, so interpolate the displacement and read it once.
        if(oneSource && all(lessThan(fade,vec4(0.))) && nodes[0].z==nodes[1].z && nodes[0].z==nodes[2].z && nodes[0].z==nodes[3].z){
            vec2 move=mix(mix(nodes[0].xy,nodes[1].xy,h.x),mix(nodes[2].xy,nodes[3].xy,h.x),h.y);
            color=nodes[0].z<.5?textureLod(first,uv+TO_FIRST(move),0).rgb:textureLod(last,uv-TO_LAST(move),0).rgb;
        }
#endif
        // Move towards screen space only by the improvement it offers
        // over the weighted projection error. Keep at least 35% of the
        // moving image on ambiguous edges. Fade at timed endpoints.
        float gain=max(0.,disagreement/mass-rgbDistance(a,b));
        float hold=min(.65,gain/max(.0001,rgbDistance(color,mid)));
        // Where the pictures match along the motion, it explains what
        // changes. Then only pixels that stay the same can stand still.
        float explained=mix(mix(match.x,match.y,h.x),mix(match.z,match.w,h.x),h.y);
        float same=1.-smoothstep(.002,.013,rgbDistance(a,b));
        hold*=1.-explained*(1.-same);
        // Keep bright strokes that agree at the same screen position
        // even if the neural matte missed a thin piece of the glyph.
        // The letters of a moving text overlap too, but by chance.
        vec3 sharedTone=min(a,b);
        float peak=max(max(sharedTone.r,sharedTone.g),sharedTone.b);
        float floorRGB=min(min(sharedTone.r,sharedTone.g),sharedTone.b);
        float stroke=max(smoothstep(.74,.92,floorRGB),
                         smoothstep(.24,.45,peak-floorRGB)*smoothstep(.43,.75,peak));
        hold=max(hold,stroke*same*smoothstep(0.,.2,1.-explained));
        color=mix(color,mid,TO_FIRST(TO_LAST(hold)));
#ifdef SLEET_PAN_EDGE
        if(coverage>0. || under.x+under.z!=0.){
            float alpha;
            vec3 ink=projectLabel(uv,rigidShift,coverage,true,alpha);
            color=revealLabelBackground(mix(color,ink,alpha),uv,backdrop,under,alpha);
        }
#endif
#ifdef SLEET_PAN_LAYERS
        if(isPan(scene) && !oneSource)color=blendPanLayers(uv,layers,color,a,b,coverage);
#endif
        if(edge.overlaps){
            float across=panelDistance(at,edge.left);
            if(across<edge.width)color=panelColor(q,edge.fit,across,edge.left?1.:-1.);
        }
        draw(q,color);
    }
  }
}
