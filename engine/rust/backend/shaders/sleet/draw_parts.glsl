// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Synthesis has far more branches than one picture needs, and all of them
// share one set of registers. Most pictures are ordinary motion, which then
// took almost twice as long. So the fast model has a variant for ordinary
// motion, one for camera turns and one for everything else. Each draws only
// its own workgroups, and synth_select starts only the variants that have any.
// Needs scene.glsl.

// Neither a change of light, a whole-screen transition nor a panel surface.
bool plainMotion(vec4 scene,vec4 left,vec4 right){
    return scene.y==0. && scene.z==0. && !usesPanelSurface(scene,left,right);
}
bool hasPanel(vec4 panel){return panel.w>.5;}
bool panelCovers(ivec2 origin,vec4 left,vec4 right){
    bool leftSide=origin.x<1280;
    vec4 panel=leftSide?left:right;
    int nearSide=leftSide?origin.x:2496-origin.x;
    return hasPanel(panel) && nearSide<max(panel.y,panel.z);
}
