// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// A workgroup of the synthesis always covers 64x16 units, because the grids that it shares do. It draws the pixels whose
// centres lie there, in blocks of 2x2. At 2560x1440 each of the 256 lanes has one block. Smaller pictures leave lanes
// idle, larger ones take several rounds:
//     EACH_BLOCK{ ...; EACH_PIXEL{ ivec2 q=target; ... } }
// Needs picture.glsl.
const int TILE_WIDTH=(64*WIDTH+2559)/2560,TILE_HEIGHT=(16*HEIGHT+1439)/1440;
const int COLUMNS=(TILE_WIDTH+1)/2,LINES=(TILE_HEIGHT+1)/2;
const int ROUNDS=SAME?1:(COLUMNS*LINES+255)/256;

ivec2 block;     // its first pixel
ivec2 blockEnd;  // where the pixels of the workgroup end
vec2 middle;     // the block's centre in units

// The first pixel whose centre is not before a place in units.
ivec2 firstPixel(ivec2 at){
    return SAME?at:(2*at*ivec2(WIDTH,HEIGHT)+ivec2(2559,1439))/ivec2(5120,2880);
}
bool openBlock(int round){
    ivec2 origin=ivec2(gl_WorkGroupID.xy)*ivec2(64,16);
    int lane=int(gl_LocalInvocationIndex);
    if(SAME){
#ifndef SLEET_FAST
        lane=int(gl_SubgroupID*gl_SubgroupSize+gl_SubgroupInvocationID);
#endif
        // Consecutive sets of four lanes cover one 4x4 recovery cell.
        // Each subgroup still covers 16x8 pixels, with two per axis per lane.
        block=origin+ivec2((lane&1)+2*((lane/4)%4)+8*(lane/32%4),(lane/2)%2+(lane/16%2)*2+lane/128*4)*2;
        middle=vec2(block)+1.;
        return true;
    }
    int i=lane+256*round;
    block=firstPixel(origin)+2*ivec2(i%COLUMNS,i/COLUMNS);
    blockEnd=firstPixel(origin+ivec2(64,16));
    middle=(vec2(block)+1.)*vec2(2560.,1440.)/vec2(WIDTH,HEIGHT);
    // A block can hang over the end of the workgroup by one pixel.
    middle=min(middle,vec2(origin+ivec2(64,16))-.01);
    return all(lessThan(block,blockEnd));
}
ivec2 blockPixel(int i){return block+ivec2(i&1,i>>1);}
bool skipPixel(ivec2 q){return !SAME && any(greaterThanEqual(q,blockEnd));}
ivec2 target;
bool openPixel(int i){
    target=blockPixel(i);
    return !skipPixel(target);
}
#define EACH_BLOCK for(int round=0;round<ROUNDS;round++)if(openBlock(round))
#define EACH_PIXEL for(int i=0;i<4;i++)if(openPixel(i))
