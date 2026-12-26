// SPDX-License-Identifier: GPL-3.0-or-later

// The earlier visibility fit scores individual vertices. At an object
// boundary the four projections can still disagree on the visible side.
// Rank their two source colours, the unwarped pair and the alternative
// motion against the existing reconstruction. The frozen network uses
// 38 inputs, 4 ReLU units and six logits.
struct BlendContext {
    vec2 offset;
    float separation;
    float trust;
    float support;
    vec4 geometry;
};

// Geometry is constant across the lane's four pixels. Evaluate this
// part of the first affine transform once, before the pixel loop.
BlendContext blendContext(vec2 local,float hud,float labelWeight,float covered,bool pan){
    ivec2 node0=ivec2(local+3.)/8;
    int site=node0.x+9*node0.y;
    vec4 node=nodes[site];
    vec2 vPrimary=node.xy,vSecondary=alternateOffset[site];
    vec3 gaps=vec3(length(vPrimary*outputSize),length(vSecondary*outputSize),length((vPrimary-vSecondary)*outputSize));
    vec4 geometry0=vec4(2.*node.z-1.,node.w,anchorWeight[site],.2*alternateSupport[site]);
    vec4 geometry1=vec4(hud,labelWeight,covered,float(pan));
    vec3 ratios=gaps/(1.+gaps);
    vec4 geometry2=vec4(gaps*(1./32.),ratios.x);
    vec4 geometry=vec4(1.18166411,0.482049257,0.79072845,1.13863444)
        +mat4(
            vec4(-0.106218494,1.06885242,-0.866599619,-0.0731600747),
            vec4(2.57387877,-0.607936561,-0.261686563,5.68883705),
            vec4(4.02301121,1.17696214,2.00513697,2.54103231),
            vec4(-4.66497421,2.95268035,2.9448266,1.91875815))*geometry0
        +mat4(
            vec4(0.907126248,0.386458844,0.508892238,-1.44656682),
            vec4(-1.35399413,0.498142928,0.408210307,3.09027839),
            vec4(0.846583843,-0.180141941,-0.197413608,0.333833665),
            vec4(0.0766472295,-0.100071847,-0.181846559,-0.273038089))*geometry1
        +mat4(
            vec4(0.35436672,-0.102392524,-0.124651514,-0.300611496),
            vec4(-0.639636517,-0.128804415,-0.192032844,-1.11916625),
            vec4(-0.546815217,-0.0669053048,-0.0976904258,-0.328827441),
            vec4(-0.682830989,0.160011053,0.0450945981,0.364582181))*geometry2
        +mat2x4(
            vec4(0.284493297,0.106910869,0.114066102,0.85302496),
            vec4(0.724376082,0.213534921,0.337158501,0.39019087))*ratios.yz;
    return BlendContext(vSecondary,gaps.z,(1.-hud)*(1.-labelWeight),alternateSupport[site],geometry);
}

// Four consecutive lanes own the four 2x2 quadrants of a 4x4 cell.
// Compare pixels at the same phase in each quadrant. Every lane must
// participate even if the screen lock will discard its correction.
vec4 regionMean(vec4 x){
    // Partial tiles and the final round may skip a quadrant. All four
    // partners must participate in both shuffles.
    if(!SAME){
        uint lanes=subgroupOr(1u<<gl_SubgroupInvocationID);
        if(((lanes>>(gl_SubgroupInvocationID&~3u))&15u)!=15u)return x;
    }
    x+=subgroupShuffleXor(x,1);
    return .25*(x+subgroupShuffleXor(x,2));
}

vec3 blendBoundary(BlendContext ctx,Projection projection,vec2 uv,vec3 a,vec3 b,vec3 mid,vec3 c){
    vec3 wa=projection.firstWarp,wb=projection.lastWarp;
    vec4 local0=vec4(projection.disagreement,rgbDistance(a,b),rgbDistance(c,wa),rgbDistance(c,wb));
    vec4 local1=vec4(rgbDistance(c,mid),rgbDistance(wa,a),rgbDistance(wb,b),rgbDistance(projection.color,c));
    vec4 local2=vec4(rgbDistance(wa,b),rgbDistance(wb,a),rgbDistance(c,a),rgbDistance(c,b));

    vec2 l=uv+TO_FIRST(ctx.offset),r=uv-TO_LAST(ctx.offset);
    vec3 ya=textureLod(first,l,0).rgb,yb=textureLod(last,r,0).rgb;
    vec4 local3=vec4(rgbDistance(ya,yb),rgbDistance(TEMPORAL(ya,yb),c),rgbDistance(ya,wa),rgbDistance(yb,wb));
    // The hidden weights absorb the 8x training scale of the local
    // RGB distances. Two more vec4 inputs pool the primary and
    // alternate residuals across the cell.
    vec4 hidden=max(vec4(0.),ctx.geometry
        +mat4(
            vec4(7.39476824,6.18874741,8.36452866,-2.74155307),
            vec4(-1.80119097,0.773577213,0.485089213,0.0163804721),
            vec4(-0.377889603,3.52750468,9.80962944,-1.50159144),
            vec4(0.429001004,7.88760614,4.70538521,-1.47502756))*local0
        +mat4(
            vec4(-0.772783518,-2.04456496,-2.39896846,-5.39169502),
            vec4(2.56088972,-0.836157978,2.66974616,-0.644058049),
            vec4(3.12979245,2.05422783,0.156521767,-0.387631685),
            vec4(-53.3787804,-50.3861809,-63.4824028,33.6164169))*local1
        +mat4(
            vec4(-0.955431342,-0.339311898,1.18350983,1.05805147),
            vec4(-0.328952134,1.61215401,-0.256287128,1.06236339),
            vec4(-0.402603924,0.429191709,0.489314288,3.65644145),
            vec4(-0.19470574,0.261909425,0.243153036,3.42597175))*local2
        +mat4(
            vec4(-1.82324135,-3.05264783,-3.66992497,-1.40253556),
            vec4(-10.241436,1.20945728,-0.622403562,-5.18810034),
            vec4(6.92854595,-1.37949193,6.16737223,0.269091278),
            vec4(7.96762848,5.03215599,0.0499427915,0.675782621))*local3
        +mat4(
            vec4(8.10577202,0.390746236,1.57693768,-7.42324114),
            vec4(-0.161735371,1.43674934,1.56781077,2.25504017),
            vec4(1.21205866,-4.99014235,5.99185133,-7.66880226),
            vec4(4.15705872,4.67910099,-5.44499207,-6.87821913))*regionMean(local0)
        +mat4(
            vec4(3.84582973,-4.81837702,-4.95104074,1.52354872),
            vec4(-5.63997316,-1.35774565,-2.78781986,-3.10713506),
            vec4(2.1598742,-11.9190464,10.5092697,-1.58358061),
            vec4(6.21068525,11.9955196,-9.43724537,-0.513171434))*regionMean(local3));
    // First and last warp, first and last screen sample, then both
    // sources under the alternative motion. Bound logits before exp.
    vec4 score0=vec4(-0.822093368,-0.795119345,-0.0289547574,-0.0272156857)
        +mat4(
            vec4(-1.28656614,-1.33158612,-0.117367156,-0.127675191),
            vec4(-0.883586586,-1.30684114,-0.11861451,-0.0229065493),
            vec4(-1.43977332,-1.10195768,-0.173449948,-0.230348453),
            vec4(0.965453029,0.965198576,-1.10310006,-1.1016295))*hidden;
    vec2 score1=vec2(-0.309391916,-0.269668341)
        +mat4x2(
            vec2(-0.840844512,-1.01183128),
            vec2(1.07349384,-0.169951096),
            vec2(-0.192150071,0.833905399),
            vec2(-0.830043674,-0.799720585))*hidden;
    score0=exp(clamp(score0,vec4(-15.),vec4(11.)));
    score1=exp(clamp(score1,vec2(-15.),vec2(11.)));

    // Include the current colour with fixed weight 1. Reject alternate
    // samples when their motion lacks support or the sampler clamps.
    bool inside=all(lessThanEqual(max(abs(l-.5),abs(r-.5)),vec2(.5)));
    if(!inside || ctx.support<=0.)score1=vec2(0.);
    float mass=1.+score0.x+score0.y+score0.z+score0.w+score1.x+score1.y;
    vec3 update=((wa-c)*score0.x+(wb-c)*score0.y+(a-c)*score0.z+(b-c)*score0.w
                +(ya-c)*score1.x+(yb-c)*score1.y)/mass;

    // Bound the mean absolute RGB change by source disagreement and
    // an absolute ceiling. Decline corrections over stationary marks,
    // resolved labels, screen edges and uniform fast camera motion.
    float budget=min(0.045,projection.disagreement);
    float change=dot(abs(update),vec3(1./3.));
    float selected=(1.-smoothstep(.006,.125,local1.w))
                  *smoothstep(.001,.015,local1.x)*smoothstep(.001,.012,projection.disagreement);
    float trusted=projection.clipped?0.:ctx.trust*(1.-.5*smoothstep(24.,72.,projection.speed));
    float uniformMotion=(1.-smoothstep(1.,7.,ctx.separation))*smoothstep(12.,40.,projection.speed);
    float scale=trusted*selected*(1.-uniformMotion)*budget/(budget+change+1e-6);
    return c+TO_FIRST(TO_LAST(scale))*update;
}
