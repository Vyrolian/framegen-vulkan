// SPDX-License-Identifier: GPL-3.0-or-later
// Shared parts of the seed network. It finds where each part of the newer source was in the older one by comparing
// learned features of the whole picture, so its reach does not depend on a search window.
// Tensors are images. Four channels share a texel, and the groups of four lie side by side.
#extension GL_EXT_control_flow_attributes : require
#extension GL_EXT_samplerless_texture_functions : require
#ifdef USE_FP16
#extension GL_EXT_shader_explicit_arithmetic_types_float16 : require
#ifdef MATRICES
#extension GL_KHR_cooperative_matrix : require
#extension GL_KHR_memory_scope_semantics : require
#extension GL_KHR_shader_subgroup_basic : require
#pragma use_vulkan_memory_model
// Sixteen cells times sixteen channels in one instruction. Weights and features are staged in shared memory, one row
// for each input channel or cell.
#define CELLS coopmat<float16_t,gl_ScopeSubgroup,16,16,gl_MatrixUseA>
#define WEIGHTS coopmat<float16_t,gl_ScopeSubgroup,16,16,gl_MatrixUseB>
#define SUMS coopmat<float16_t,gl_ScopeSubgroup,16,16,gl_MatrixUseAccumulator>
#define ROWS gl_CooperativeMatrixLayoutRowMajor
#endif
#define V4 f16vec4
#define M4 f16mat4
#define BLOCK f16vec4
BLOCK pack(V4 v){return v;}
V4 unpack(BLOCK v){return v;}
V4 halves(uvec2 w){return V4(unpackFloat2x16(w.x),unpackFloat2x16(w.y));}
#else
// Keep shared memory at the size of the 16-bit variant.
#define V4 vec4
#define M4 mat4
#define BLOCK uvec2
BLOCK pack(V4 v){return uvec2(packHalf2x16(v.xy),packHalf2x16(v.zw));}
V4 unpack(BLOCK v){return vec4(unpackHalf2x16(v.x),unpackHalf2x16(v.y));}
V4 halves(uvec2 w){return vec4(unpackHalf2x16(w.x),unpackHalf2x16(w.y));}
#endif
// Channel groups of the fine grid's features, the coarse grid's and the keys.
#define FINE4 8
#define COARSE4 16
#define KEY4 12
// A fine cell covers one 8x8 tile of the 896-wide search level, a coarse one 2x2 fine ones.
const ivec2 fineSize=ivec2(112,58),coarseSize=ivec2(56,29);
bool within(ivec2 p,ivec2 size){return all(greaterThanEqual(p,ivec2(0)))&&all(lessThan(p,size));}
// A table holds 4x4 matrices column by column, eight 32-bit words each.
#define TABLE(slot,name) layout(binding=slot,std140) uniform name##Table{uvec4 name[4096];}
// The same as a storage buffer, for matrices and for reads that differ between invocations.
#define BUFFER(name) layout(binding=64,std430) readonly buffer name##Table{uvec4 name[];}
#define MATRIX(name,k) M4(halves(name[2*(k)].xy),halves(name[2*(k)].zw),halves(name[2*(k)+1].xy),halves(name[2*(k)+1].zw))
#define VECTOR(name,k) halves(((k)&1)==0?name[(k)/2].xy:name[(k)/2].zw)
// Biases follow the matrices of their layer. A matrix takes the room of four vectors.
#define BIAS(name,matrices,k) VECTOR(name,4*(matrices)+(k))
V4 relu(V4 v){return max(v,V4(0));}
// Without matrices a layer gives each subgroup one group of output channels for 8x4 cells: its lanes then read the same weights, and
// the small grids still give the GPU enough work to run side by side.
ivec2 cellOf(int groups){return ivec2(gl_WorkGroupID.x/groups,gl_WorkGroupID.y)*ivec2(8,4)+ivec2(gl_LocalInvocationID.xy);}
int channelsOf(int groups){return int(gl_WorkGroupID.x)%groups;}
