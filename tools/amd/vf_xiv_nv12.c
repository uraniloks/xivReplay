/*
 * SPDX-License-Identifier: LGPL-2.1-or-later
 * xivReplay: BGRA Desktop Duplication -> full-range NV12, on the same D3D11 device.
 * This filter is part of the optional modified FFmpeg worker.
 */
#include "config.h"
#include <windows.h>
#define COBJMACROS
#include <d3d11.h>
#include "libavutil/hwcontext.h"
#include "libavutil/hwcontext_d3d11va.h"
#include "filters.h"
#include "video.h"
#include "xiv_shader.h"

typedef struct XivContext {
    ID3D11ComputeShader *shader;
    AVBufferRef *source;
    AVFrame *nv12;
    int64_t converted, repeated;
} XivContext;

static void reset(XivContext *s)
{
    if (s->shader)
        ID3D11ComputeShader_Release(s->shader);
    s->shader = NULL;
    av_buffer_unref(&s->source);
    av_frame_free(&s->nv12);
}

static av_cold void uninit(AVFilterContext *ctx)
{
    XivContext *s = ctx->priv;
    av_log(ctx, AV_LOG_VERBOSE, "Converted %"PRId64", reused %"PRId64" frames\n",
           s->converted, s->repeated);
    reset(s);
}

static int config_output(AVFilterLink *out)
{
    AVFilterContext *ctx = out->src;
    XivContext *s = ctx->priv;
    AVFilterLink *in = ctx->inputs[0];
    FilterLink *il = ff_filter_link(in), *ol = ff_filter_link(out);
    AVHWFramesContext *src, *dst;
    AVD3D11VADeviceContext *dev;
    HRESULT hr;

    reset(s);
    if (!il->hw_frames_ctx || ((in->w | in->h) & 1))
        return AVERROR(EINVAL);
    src = (AVHWFramesContext *)il->hw_frames_ctx->data;
    if (src->sw_format != AV_PIX_FMT_BGRA || src->initial_pool_size ||
        src->width != in->w || src->height != in->h)
        return AVERROR(EINVAL);
    dev = src->device_ctx->hwctx;
    hr = ID3D11Device_CreateComputeShader(dev->device, xiv_shader, sizeof(xiv_shader),
                                         NULL, &s->shader);
    if (FAILED(hr)) {
        av_log(ctx, AV_LOG_ERROR, "CreateComputeShader: %08lx\n", hr);
        return AVERROR_EXTERNAL;
    }
    out->w = in->w;
    out->h = in->h;
    out->sample_aspect_ratio = in->sample_aspect_ratio;
    out->time_base = in->time_base;
    ol->frame_rate = il->frame_rate;
    ol->hw_frames_ctx = av_hwframe_ctx_alloc(src->device_ref);
    if (!ol->hw_frames_ctx)
        return AVERROR(ENOMEM);
    dst = (AVHWFramesContext *)ol->hw_frames_ctx->data;
    dst->format = AV_PIX_FMT_D3D11;
    dst->sw_format = AV_PIX_FMT_NV12;
    dst->width = in->w;
    dst->height = in->h;
    ((AVD3D11VAFramesContext *)dst->hwctx)->BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    s->nv12 = av_frame_alloc();
    if (!s->nv12)
        return AVERROR(ENOMEM);
    return av_hwframe_ctx_init(ol->hw_frames_ctx);
}

static int convert(AVFilterContext *ctx, const AVFrame *in, AVFrame *out)
{
    AVHWFramesContext *frames = (AVHWFramesContext *)out->hw_frames_ctx->data;
    AVD3D11VADeviceContext *dev = frames->device_ctx->hwctx;
    ID3D11DeviceContext *dc = dev->device_context;
    XivContext *s = ctx->priv;
    ID3D11ShaderResourceView *src = NULL, *empty = NULL;
    ID3D11UnorderedAccessView *planes[2] = { NULL, NULL }, *none[2] = { NULL, NULL };
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = { .ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D };
    HRESULT hr;

    hr = ID3D11Device_CreateShaderResourceView(dev->device, (ID3D11Resource *)in->data[0],
                                              NULL, &src);
    if (FAILED(hr))
        goto done;
    for (int i = 0; i < 2; i++) {
        view.Format = i ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM;
        hr = ID3D11Device_CreateUnorderedAccessView(dev->device, (ID3D11Resource *)out->data[0],
                                                   &view, &planes[i]);
        if (FAILED(hr))
            goto done;
    }
    dev->lock(dev->lock_ctx);
    // ddagrab may have just rendered the cursor into the input texture.
    ID3D11DeviceContext_OMSetRenderTargets(dc, 0, NULL, NULL);
    ID3D11DeviceContext_CSSetShader(dc, s->shader, NULL, 0);
    ID3D11DeviceContext_CSSetShaderResources(dc, 0, 1, &src);
    ID3D11DeviceContext_CSSetUnorderedAccessViews(dc, 0, 2, planes, NULL);
    ID3D11DeviceContext_Dispatch(dc, (in->width + 15) / 16, (in->height + 15) / 16, 1);
    ID3D11DeviceContext_CSSetUnorderedAccessViews(dc, 0, 2, none, NULL);
    ID3D11DeviceContext_CSSetShaderResources(dc, 0, 1, &empty);
    ID3D11DeviceContext_CSSetShader(dc, NULL, NULL, 0);
    dev->unlock(dev->lock_ctx);
done:
    for (int i = 0; i < 2; i++)
        if (planes[i])
            ID3D11UnorderedAccessView_Release(planes[i]);
    if (src)
        ID3D11ShaderResourceView_Release(src);
    if (FAILED(hr)) {
        av_log(ctx, AV_LOG_ERROR, "D3D11 texture view: %08lx\n", hr);
        return AVERROR_EXTERNAL;
    }
    return 0;
}

static int filter_frame(AVFilterLink *link, AVFrame *in)
{
    AVFilterContext *ctx = link->dst;
    XivContext *s = ctx->priv;
    AVFilterLink *ol = ctx->outputs[0];
    AVFrame *out = NULL;
    int ret = AVERROR(EINVAL);

    if (!in->buf[0] || in->data[1] || in->width != ol->w || in->height != ol->h)
        goto fail;

    // ddagrab only references the same buffer when it duplicates a frame.
    // Pin it until the next input arrives to prevent pool/address reuse.
    if (!s->source || s->source->buffer != in->buf[0]->buffer) {
        av_buffer_unref(&s->source);
        av_frame_unref(s->nv12);
        ret = av_hwframe_get_buffer(ff_filter_link(ol)->hw_frames_ctx, s->nv12, 0);
        if (ret < 0)
            goto fail;
        ret = convert(ctx, in, s->nv12);
        if (ret < 0)
            goto fail;
        s->source = av_buffer_ref(in->buf[0]);
        if (!s->source) {
            ret = AVERROR(ENOMEM);
            goto fail;
        }
        s->converted++;
    } else {
        s->repeated++;
    }

    // Only the texture is reused. Keep timestamps and properties of this input.
    out = av_frame_clone(s->nv12);
    if (!out) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    ret = av_frame_copy_props(out, in);
    if (ret < 0)
        goto fail;
    out->colorspace = AVCOL_SPC_BT709;
    out->color_range = AVCOL_RANGE_JPEG;
    av_frame_free(&in);
    return ff_filter_frame(ol, out);

fail:
    av_frame_free(&in);
    av_frame_free(&out);
    return ret;
}

static const AVFilterPad inputs[] = {
    { .name = "default", .type = AVMEDIA_TYPE_VIDEO, .filter_frame = filter_frame }
};
static const AVFilterPad outputs[] = {
    { .name = "default", .type = AVMEDIA_TYPE_VIDEO, .config_props = config_output }
};

const FFFilter ff_vf_xiv_nv12 = {
    .p.name         = "xiv_nv12",
    .p.description  = NULL_IF_CONFIG_SMALL("Convert D3D11 BGRA desktop frames to NV12"),
    .priv_size      = sizeof(XivContext),
    .uninit         = uninit,
    FILTER_INPUTS(inputs),
    FILTER_OUTPUTS(outputs),
    FILTER_SINGLE_PIXFMT(AV_PIX_FMT_D3D11),
    .flags_internal = FF_FILTER_FLAG_HWFRAME_AWARE,
};
