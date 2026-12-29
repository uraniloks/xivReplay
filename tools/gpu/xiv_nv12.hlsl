// SPDX-License-Identifier: LGPL-2.1-or-later
// Compile one shader per SDR conversion. No per-pixel mode branch.
// AMF expects full BT.709. NVENC's packed RGB path uses limited BT.601.
// The CPU bridge on hybrid laptops previously converted full-range RGB to full NV12.
// One thread writes an entire NV12 chroma sample and its four luma samples.
Texture2D<float4> screen : register(t0);
RWTexture2D<unorm float> luma : register(u0);
RWTexture2D<unorm float2> chroma : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    uint2 p = id.xy * 2;
    uint width, height;
    screen.GetDimensions(width, height);
    if (p.x >= width || p.y >= height)
        return;

    float3 a = screen[p].rgb;
    float3 b = screen[p + uint2(1, 0)].rgb;
    float3 c = screen[p + uint2(0, 1)].rgb;
    float3 d = screen[p + uint2(1, 1)].rgb;
#if XIV_MODE == 0
    const float3 y = float3(0.2126, 0.7152, 0.0722);
    const float3 u = float3(-0.114572, -0.385428, 0.500000);
    const float3 v = float3(0.500000, -0.454153, -0.045847);
    const float cOffset = 0.5;
#else
    const float3 y = float3(0.299, 0.587, 0.114);
    const float3 u = float3(-0.168736, -0.331264, 0.5);
    const float3 v = float3(0.5, -0.418688, -0.081312);
    const float cOffset = 128.0 / 255.0;
#endif
#if XIV_MODE == 1
    const float yScale = 219.0 / 255.0;
    const float yOffset = 16.0 / 255.0;
    const float cScale = 224.0 / 255.0;
#else
    const float yScale = 1.0, yOffset = 0.0, cScale = 1.0;
#endif
    luma[p]               = dot(a, y) * yScale + yOffset;
    luma[p + uint2(1, 0)] = dot(b, y) * yScale + yOffset;
    luma[p + uint2(0, 1)] = dot(c, y) * yScale + yOffset;
    luma[p + uint2(1, 1)] = dot(d, y) * yScale + yOffset;

    float3 rgb = (a + b + c + d) * 0.25;
    chroma[id.xy] = float2(dot(rgb, u), dot(rgb, v)) * cScale + cOffset;
}
