// SPDX-License-Identifier: GPL-3.0-or-later

// How the largest small copies of the pictures are read around a vertex.
const vec2 size=vec2(2560.,1440.),pixel=1./size;
const vec2 grid=vec2(1792.,928.);
// Every second place of a grid of 4x4, like the black fields of a chess board.
const int samples=8;
vec2 place(int k){return vec2(2*(k%2)+((k/2)&1),k/2)*4.-6.;}

// The brightness between four texels. xy: its slope.
vec3 between(vec4 v,vec2 w){
    vec2 rows=mix(v.wx,v.zy,w.x);
    return vec3(mix(v.z-v.w,v.y-v.x,w.y),rows.y-rows.x,mix(rows.x,rows.y,w.y));
}
vec2 texel(vec2 p){return p*pixel*grid-.5;}
#define LOOK(source,p) between(textureGather(source,(floor(texel(p))+1.)/grid),fract(texel(p)))
