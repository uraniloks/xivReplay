// SPDX-License-Identifier: LGPL-2.1-or-later
// Full-range BT.709, matching the SDR AMF converter used by xivReplay.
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
    const float3 y = float3(0.2126, 0.7152, 0.0722);
    luma[p]               = dot(a, y);
    luma[p + uint2(1, 0)] = dot(b, y);
    luma[p + uint2(0, 1)] = dot(c, y);
    luma[p + uint2(1, 1)] = dot(d, y);

    float3 rgb = (a + b + c + d) * 0.25;
    chroma[id.xy] = float2(dot(rgb, float3(-0.114572, -0.385428, 0.500000)),
                           dot(rgb, float3( 0.500000, -0.454153,-0.045847))) + 0.5;
}
