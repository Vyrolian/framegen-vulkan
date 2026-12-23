// SPDX-License-Identifier: GPL-3.0-or-later
// Shared parts of the seed network's light layers. Each cell multiplies one row of inputs with the weights.
// INPUTS4 is the number of input groups, a multiple of four, OUTPUTS4 that of the output groups. GRID is the size.
layout(binding=48,rgba16f) uniform writeonly image2D features;
// For each input a row of outputs, then the biases.
BUFFER(weights);
#define BIASES(o) VECTOR(weights,4*INPUTS4*OUTPUTS4+(o))
#ifdef MATRICES
// One workgroup takes 32 cells, and each subgroup sixteen of the output channels. The inputs are fetched once for all
// outputs: each lane has its own cell, and the subgroups share that cell's groups.
const int COUNT=32,TILES=COUNT/16,PARTS=OUTPUTS4/4;
layout(local_size_x=32*PARTS) in;
// Eight values of padding spread the rows over the memory banks.
const int ROW=4*INPUTS4+8;
shared float16_t cells[COUNT*ROW];
int lane=int(gl_SubgroupInvocationID),part=int(gl_SubgroupID),number=int(gl_WorkGroupID.x)*COUNT+lane;
// The last group may have lanes without a cell. They do the work of the last cell and drop it.
ivec2 cell=ivec2(min(number,GRID.x*GRID.y-1)%GRID.x,min(number,GRID.x*GRID.y-1)/GRID.x);
void put(int i,V4 v){[[unroll]] for(int k=0;k<4;k++)cells[lane*ROW+4*i+k]=v[k];}
// Every subgroup must have put its inputs. The products take their place.
void finish(){
    barrier();
    SUMS sum[TILES];
    [[unroll]] for(int b=0;b<TILES;b++)sum[b]=SUMS(0.);
    [[unroll]] for(int i=0;i<INPUTS4/4;i++){
        WEIGHTS w;
        coopMatLoad(w,weights,2*(4*i*OUTPUTS4+part),OUTPUTS4/2,ROWS);
        [[unroll]] for(int b=0;b<TILES;b++){
            CELLS a;
            coopMatLoad(a,cells,16*b*ROW+16*i,ROW,ROWS);
            sum[b]=coopMatMulAdd(a,w,sum[b]);
        }
    }
    barrier();
    [[unroll]] for(int b=0;b<TILES;b++)coopMatStore(sum[b],cells,16*b*ROW+16*part,ROW,ROWS);
    barrier();
    [[unroll]] for(int o=4*part;o<4*part+4;o++){
        int n=lane*ROW+4*o;
        V4 v=V4(cells[n],cells[n+1],cells[n+2],cells[n+3]);
        if(number<GRID.x*GRID.y)imageStore(features,cell+ivec2(o*GRID.x,0),vec4(relu(v+BIASES(o))));
    }
}
#else
// Each subgroup has one group of output channels for 8x4 cells.
layout(local_size_x=8,local_size_y=4) in;
const int PARTS=1,part=0;
ivec2 cell=cellOf(OUTPUTS4);
int o=channelsOf(OUTPUTS4);
V4 sum=V4(0.);
void put(int i,V4 v){[[unroll]] for(int k=0;k<4;k++)sum+=VECTOR(weights,(4*i+k)*OUTPUTS4+o)*v[k];}
void finish(){if(within(cell,GRID))imageStore(features,cell+ivec2(o*GRID.x,0),vec4(relu(sum+BIASES(o))));}
#endif
// Add up what the parts found out about their cell.
#ifdef SHARED_SUMS
#ifdef MATRICES
shared vec4 partial[COUNT*PARTS];
vec4 together(vec4 v){
    partial[lane*PARTS+part]=v;
    barrier();
    v=vec4(0.);
    [[unroll]] for(int p=0;p<PARTS;p++)v+=partial[lane*PARTS+p];
    return v;
}
#else
vec4 together(vec4 v){return v;}
#endif
#endif
