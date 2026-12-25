// SPDX-License-Identifier: GPL-3.0-or-later

// choose_layer writes one RGBA16F texel per pair. x selects the motion
// model. w is the zoom scale for ZOOM and the panel hint for ordinary motion.
const float LOCAL_SLIDE=-1., MOTION=0., PAN=1., SWEEP=1.5;
const float ZOOM=2., SLIDE=3., TRANSLATION=4.;

// TRANSLATION owns yz for displacement. Other modes use y for lighting
// and z for a full-screen decision that takes precedence over panels.
const float FADE=1., EXPOSURE=2.;
const float DISSOLVE=-1., HOLD_NEAREST=1., REVEAL_LAST=2.;
bool isTranslation(vec4 scene){return scene.x==TRANSLATION;}
bool isScreenTransition(vec4 scene){return !isTranslation(scene) && scene.z!=0.;}
bool supportsExposure(vec4 scene){return scene.x==MOTION || scene.x==PAN;}
bool isPan(vec4 scene){return scene.x==PAN || scene.x==SWEEP;}
bool usesSlide(vec4 scene){return scene.x==SLIDE || scene.x==LOCAL_SLIDE;}

// Local slides need the field where the tile has too little support.
bool needsMotionField(vec4 scene){
    return scene.x<=SWEEP && scene.y==0. && scene.z==0.;
}

// The fit pass compares the order of source colours. It covers the
// 224x116 patch grid with 16x8 groups. Each group writes four bounds,
// including the partial row along the bottom edge.
const float changeFloor=.032;
const uvec2 boundGrid=uvec2(14u*4u,15u);

float rgbDistance(vec3 a,vec3 b){return dot(abs(a-b),vec3(1./3.));}

// Layout of the 896x464 RGBA16F choice image. Camera fitting reuses
// the upper left for alternate motion. The right side holds the smaller
// fields below, with the last texel reserved for the scene decision.
const ivec2 cameraOrigin=ivec2(448,0);         // 112x58
const ivec2 coverageOrigin=ivec2(560,0);       // 112x58
const ivec2 regionalOrigin=ivec2(672,406);     // 112x58
// Below the 448x232 alternate grid. Both HUD and context cover 80x180 runs.
#define HUD_ORIGIN ivec2(0,240)
const ivec2 subjectOrigin=ivec2(128,240);      // 160x90 on a Fast pan
// Confidence-weighted subject displacement and local background motion.
// These two 160x90 grids fit below the existing Fast subject field.
const ivec2 nearOrigin=ivec2(128,330);
const ivec2 farOrigin=ivec2(288,330);
const ivec2 strokeOrigin=ivec2(448,59);        // 320x180, or zoom offsets
const ivec2 contextOrigin=ivec2(448,240);      // 80x180
// Pan and stationary labels share 80x90 texels at the bottom of the
// right half. Leave two rows free. Derive this address from the image
// size to keep the foreground search efficient on NVIDIA.
ivec2 labelOrigin(ivec2 size){return ivec2(size.x/2+96,size.y-92);}
const ivec2 localOrigin=ivec2(592,278);        // 160x90, or light on a sweep

// Pack three 160x90 fields into narrow strips. Keep the addressing
// common to both sides of each pass boundary.
ivec2 surfaceSite(ivec2 cell){return ivec2(768+cell.x/2,1+2*cell.y+cell.x%2);}
ivec2 secondarySite(ivec2 cell){return surfaceSite(cell)+ivec2(0,180);}
ivec2 residualSite(ivec2 cell){return ivec2(848+cell.x/4,1+4*cell.y+cell.x%4);}

const ivec2 leftPanel=ivec2(850,0),rightPanel=ivec2(851,0);

// The 642x181 reconstruction image holds two adjacent vertex grids.
const ivec2 secondGrid=ivec2(321,0);

// Vertex fitting and the panel surface share storage. Both writers and
// synthesis must agree on which field is present. A coherent translation
// already establishes camera motion. Otherwise require broad support in
// the exposed view. stroke stores validity plus that fraction in w.
bool usesPanelSurface(vec4 scene,vec4 left,vec4 right){
    float support=max(left.w,right.w);
    return support>(isTranslation(scene) ? .5 : 1.+1./3.);
}
