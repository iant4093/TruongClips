// The Windows duplication surface is linear scRGB, not PQ. Specialize the
// bundled libplacebo graph for an unscaled BT.709-linear -> BT.709 frame.
// SDR reference white is 80 nits in scRGB. Do not saturate highlights or
// negative channels before the matrix. Only the final signal is TV-range.
Texture2D<float4> desktop : register(t0);
RWTexture2D<unorm float> luma : register(u0);
RWTexture2D<unorm float2> chroma : register(u1);
cbuffer Settings : register(b0) {
    uint2 extent;
    float whiteScale;
    float reserved;
    uint4 leftPhase[16];
};

// Each 16x16 group writes 32x32 luma and 16x16 chroma samples. Share the
// neighboring texels across the entire tile so all threads can contribute
// to the chroma filter after the barrier. The halo is 2/1 texels per side.
groupshared float2 uv[34][36];

float3 halfPrecision(float3 v) {
    return f16tof32(f32tof16(v));
}

float3 convert(int2 xy) {
    float4 src = desktop.Load(int3(clamp(xy, 0, int2(extent) - 1), 0));
    // Black level for the reference SDR display is 1/1000 of white.
    // Invert the BT.1886 display transfer for the normalized linear signal.
    const float black = 0.056234132519;
    float3 rgb = (pow(max(src.rgb * whiteScale, 0.0), 1.0 / 2.4) - black)
                 * (src.a / (1.0 - black));
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
    float2 c = (rgb.br - y) * float2(112.0 / 0.9278, 112.0 / 0.7874);
    return halfPrecision(float3(16.0 + y * 219.0, 128.0 + c) / 255.0);
}

[numthreads(16, 16, 1)]
void main(uint3 local : SV_GroupThreadID, uint3 group : SV_GroupID, uint idx : SV_GroupIndex) {
    int2 origin = int2(group.xy) * 32;
    for (uint i = idx; i < 36 * 34; i += 256) {
        int2 p = int2(i % 36, i / 36);
        int2 xy = origin + p - int2(2,1);
        float3 yuv = convert(xy);
        uv[p.y][p.x] = yuv.gb;
        if (all(p >= int2(2,1)) && all(p < int2(34,33)) && all(xy < int2(extent)))
            luma[xy] = clamp(yuv.r, 16.0/255.0, 235.0/255.0);
    }
    GroupMemoryBarrierWithGroupSync();
    uint2 p = local.xy * 2;
    uint2 xy = uint2(origin) + p;
    if (any(xy >= extent)) return;
    // 4:2:0, left-sited horizontally, centered vertically. Keep the same
    // footprint as the separable bilinear filter in the reference graph.
    uint col = xy.x >> 1;
    bool left = (leftPhase[col >> 7][(col >> 5) & 3] & (1u << (col & 31))) != 0;
    // Four taps per axis, including subpixel sampler precision.
    float4 horizontal = left ? float4(0.1669, 0.2496, 0.3332, 0.2503)
                             : float4(0.2504, 0.3327, 0.2506, 0.1663);
    const float4 vertical = float4(0.2089, 0.2911, 0.2911, 0.2089);
    p.x += left ? 0 : 1;
    float2 sum = 0.0;
    [unroll]
    for (uint x = 0; x < 4; ++x) {
        float2 column = 0;
        [unroll]
        for (uint y = 0; y < 4; ++y) {
            column += vertical[y] * uv[p.y + y][p.x + x];
        }
        sum += horizontal[x] * f16tof32(f32tof16(column));
    }
    chroma[xy / 2] = clamp(sum, 16.0/255.0, 240.0/255.0);
}
