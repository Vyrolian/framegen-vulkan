// SPDX-License-Identifier: GPL-3.0-or-later

// choose_layer stores a translation in yz for mode 4. In all other
// modes z selects a cut endpoint and y selects fade or relighting.
bool isTranslation(vec4 scene){return scene.x==4.;}
bool isCut(vec4 scene){return !isTranslation(scene) && scene.z>.5;}

// Ordinary motion, pan and sweep need the field. A local slide (-1)
// also needs it for tiles where the slide lacks support.
bool needsMotionField(vec4 scene){
    return scene.x<=1.5 && scene.y==0. && scene.z==0.;
}

const ivec2 leftPanel=ivec2(850,0),rightPanel=ivec2(851,0);
// Vertex fitting and the panel surface share storage. Both writers and
// synthesis must agree on which field is present. A coherent translation
// already establishes camera motion. Otherwise require broad support in
// the exposed view. stroke stores validity plus that fraction in w.
bool usesPanelSurface(vec4 scene,vec4 left,vec4 right){
    float support=max(left.w,right.w);
    return support>(isTranslation(scene) ? .5 : 1.+1./3.);
}
