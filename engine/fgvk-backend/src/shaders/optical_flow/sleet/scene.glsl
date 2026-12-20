// SPDX-License-Identifier: GPL-3.0-or-later

// A translation uses yz for displacement. Otherwise z resolves the
// whole frame in screen coordinates. Negative means a timed dissolve,
// 1 holds the first input and 2 reveals the last. Zero permits layers.
bool isTranslation(vec4 scene){return scene.x==4.;}
bool isScreenTransition(vec4 scene){return !isTranslation(scene) && scene.z!=0.;}

// Ordinary motion, pan and sweep need the field. A local slide (-1)
// also needs it for tiles where the slide lacks support.
bool needsMotionField(vec4 scene){
    return scene.x<=1.5 && scene.y==0. && scene.z==0.;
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
const ivec2 latticeOrigin=ivec2(672,232);      // 66x42, before stroke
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
