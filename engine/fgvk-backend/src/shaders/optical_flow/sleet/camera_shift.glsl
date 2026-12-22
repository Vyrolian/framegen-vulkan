// SPDX-License-Identifier: GPL-3.0-or-later

// A fast camera turn moves the picture further than a tile can search, and a
// tile alone finds many look-alikes that far away. The whole 56x29 picture
// votes on one shift instead. Each of the 7x4 groups of the coarsest search
// correlates ten shifts and the next pass picks the best. Shifts of up to
// four texels are left out because every tile searches around zero.
const ivec2 cameraGroups=ivec2(7,4);
const int cameraShifts=10;
ivec2 cameraShift(ivec2 group,int i){
    int k=cameraShifts*(group.y*cameraGroups.x+group.x)+i;
    int x=k%40;
    return ivec2(x<20 ? x-24 : x-15,k/40-3);
}
