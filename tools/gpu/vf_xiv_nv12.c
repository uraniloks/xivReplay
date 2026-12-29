/*
 * SPDX-License-Identifier: LGPL-2.1-or-later
 * xivReplay: BGRA Desktop Duplication -> NV12, with optional readback for a second GPU.
 * This filter is part of the optional modified FFmpeg worker.
 */
#include "config.h"
#include <windows.h>
#define COBJMACROS
#include <d3d11.h>
#include "libavutil/hwcontext.h"
#include "libavutil/hwcontext_d3d11va.h"
#include "libavutil/opt.h"
#include "filters.h"
#include "formats.h"
#include "video.h"
#include "xiv_shader.h"

enum XivMode { XIV_AMF, XIV_NVENC, XIV_HYBRID };

// The D3D11 frame pool cycles among a small set of textures. Each view holds
// a COM reference to its texture, so an address stays valid until eviction.
// Cache the bindings only, never infer unchanged pixels from a texture address.
typedef struct InputView {
    ID3D11Resource *texture;
    ID3D11ShaderResourceView *view;
} InputView;
typedef struct OutputView {
    ID3D11Resource *texture;
    ID3D11UnorderedAccessView *planes[2];
} OutputView;

typedef struct XivContext {
    const AVClass *class;
    int mode;
    AVBufferRef *pool;
    AVFrame *download;
    ID3D11ComputeShader *shader;
    InputView inputs[4];
    OutputView outputs[8];
    unsigned next_input, next_output;
    AVBufferRef *source;
    AVFrame *nv12;
    int64_t converted, repeated;
} XivContext;

#define FLAGS (AV_OPT_FLAG_FILTERING_PARAM | AV_OPT_FLAG_VIDEO_PARAM)
static const AVOption xiv_nv12_options[] = {
    { "mode", "Output conversion", offsetof(XivContext, mode), AV_OPT_TYPE_INT,
      { .i64 = XIV_AMF }, XIV_AMF, XIV_HYBRID, FLAGS, .unit = "mode" },
    { "amf", "D3D11 for AMF", 0, AV_OPT_TYPE_CONST, { .i64 = XIV_AMF }, 0, 0, FLAGS, .unit = "mode" },
    { "nvenc", "D3D11 for NVENC", 0, AV_OPT_TYPE_CONST, { .i64 = XIV_NVENC }, 0, 0, FLAGS, .unit = "mode" },
    { "hybrid", "System NV12 for a second GPU", 0, AV_OPT_TYPE_CONST, { .i64 = XIV_HYBRID }, 0, 0, FLAGS, .unit = "mode" },
    { NULL }
};
AVFILTER_DEFINE_CLASS(xiv_nv12);

static int query_formats(const AVFilterContext *ctx, AVFilterFormatsConfig **in,
                         AVFilterFormatsConfig **out)
{
    const XivContext *s = ctx->priv;
    int fmt = s->mode == XIV_HYBRID ? AV_PIX_FMT_NV12 : AV_PIX_FMT_D3D11;
    int ret = ff_formats_ref(ff_make_formats_list_singleton(AV_PIX_FMT_D3D11), &in[0]->formats);
    if (ret < 0)
        return ret;
    return ff_formats_ref(ff_make_formats_list_singleton(fmt), &out[0]->formats);
}

static void release_output(OutputView *out)
{
    for (int i = 0; i < 2; i++)
        if (out->planes[i])
            ID3D11UnorderedAccessView_Release(out->planes[i]);
    *out = (OutputView){ 0 };
}

static void reset(XivContext *s)
{
    for (int i = 0; i < FF_ARRAY_ELEMS(s->inputs); i++) {
        if (s->inputs[i].view)
            ID3D11ShaderResourceView_Release(s->inputs[i].view);
        s->inputs[i] = (InputView){ 0 };
    }
    for (int i = 0; i < FF_ARRAY_ELEMS(s->outputs); i++)
        release_output(&s->outputs[i]);
    s->next_input = s->next_output = 0;
    if (s->shader)
        ID3D11ComputeShader_Release(s->shader);
    s->shader = NULL;
    av_buffer_unref(&s->source);
    av_frame_free(&s->nv12);
    av_frame_free(&s->download);
    av_buffer_unref(&s->pool);
}

static av_cold void uninit(AVFilterContext *ctx)
{
    XivContext *s = ctx->priv;
    av_log(ctx, AV_LOG_VERBOSE, "Converted %"PRId64", reused %"PRId64" frames\n",
           s->converted, s->repeated);
    av_log(ctx, AV_LOG_VERBOSE, "Created %u input and %u output view sets\n",
           s->next_input, s->next_output);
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
    const BYTE *code = xiv_amf;
    size_t bytes = sizeof(xiv_amf);
    HRESULT hr;
    int ret;

    reset(s);
    if (s->mode == XIV_NVENC) {
        code = xiv_nvenc;
        bytes = sizeof(xiv_nvenc);
    } else if (s->mode == XIV_HYBRID) {
        code = xiv_hybrid;
        bytes = sizeof(xiv_hybrid);
    }
    if (!il->hw_frames_ctx || ((in->w | in->h) & 1))
        return AVERROR(EINVAL);
    src = (AVHWFramesContext *)il->hw_frames_ctx->data;
    if (src->sw_format != AV_PIX_FMT_BGRA || src->initial_pool_size ||
        src->width != in->w || src->height != in->h)
        return AVERROR(EINVAL);
    dev = src->device_ctx->hwctx;
    hr = ID3D11Device_CreateComputeShader(dev->device, code, bytes,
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
    s->pool = av_hwframe_ctx_alloc(src->device_ref);
    if (!s->pool)
        return AVERROR(ENOMEM);
    dst = (AVHWFramesContext *)s->pool->data;
    dst->format = AV_PIX_FMT_D3D11;
    dst->sw_format = AV_PIX_FMT_NV12;
    dst->width = in->w;
    dst->height = in->h;
    ((AVD3D11VAFramesContext *)dst->hwctx)->BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    s->nv12 = av_frame_alloc();
    if (!s->nv12)
        return AVERROR(ENOMEM);
    ret = av_hwframe_ctx_init(s->pool);
    if (ret < 0)
        return ret;
    av_buffer_unref(&ol->hw_frames_ctx);
    if (s->mode != XIV_HYBRID) {
        ol->hw_frames_ctx = av_buffer_ref(s->pool);
        if (!ol->hw_frames_ctx)
            return AVERROR(ENOMEM);
    }
    out->colorspace = s->mode == XIV_AMF ? AVCOL_SPC_BT709 : AVCOL_SPC_BT470BG;
    out->color_range = s->mode == XIV_NVENC ? AVCOL_RANGE_MPEG : AVCOL_RANGE_JPEG;
    return 0;
}

static HRESULT input_view(XivContext *s, ID3D11Device *device, ID3D11Resource *texture,
                          ID3D11ShaderResourceView **result)
{
    InputView *entry;
    HRESULT hr;
    for (int i = 0; i < FF_ARRAY_ELEMS(s->inputs); i++) {
        if (s->inputs[i].texture == texture) {
            *result = s->inputs[i].view;
            return S_OK;
        }
    }
    hr = ID3D11Device_CreateShaderResourceView(device, texture, NULL, result);
    if (FAILED(hr))
        return hr;
    entry = &s->inputs[s->next_input++ % FF_ARRAY_ELEMS(s->inputs)];
    if (entry->view)
        ID3D11ShaderResourceView_Release(entry->view);
    *entry = (InputView){ texture, *result };
    return S_OK;
}

static HRESULT output_views(XivContext *s, ID3D11Device *device, ID3D11Resource *texture,
                            OutputView **result)
{
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = { .ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2D };
    OutputView *entry;
    HRESULT hr;
    for (int i = 0; i < FF_ARRAY_ELEMS(s->outputs); i++) {
        if (s->outputs[i].texture == texture) {
            *result = &s->outputs[i];
            return S_OK;
        }
    }
    entry = &s->outputs[s->next_output++ % FF_ARRAY_ELEMS(s->outputs)];
    release_output(entry);
    for (int i = 0; i < 2; i++) {
        view.Format = i ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM;
        hr = ID3D11Device_CreateUnorderedAccessView(device, texture, &view, &entry->planes[i]);
        if (FAILED(hr)) {
            release_output(entry);
            return hr;
        }
    }
    entry->texture = texture;
    *result = entry;
    return S_OK;
}

static int convert(AVFilterContext *ctx, const AVFrame *in, AVFrame *out)
{
    AVHWFramesContext *frames = (AVHWFramesContext *)out->hw_frames_ctx->data;
    AVD3D11VADeviceContext *dev = frames->device_ctx->hwctx;
    ID3D11DeviceContext *dc = dev->device_context;
    XivContext *s = ctx->priv;
    ID3D11ShaderResourceView *src = NULL, *empty = NULL;
    ID3D11UnorderedAccessView *none[2] = { NULL, NULL };
    OutputView *dst = NULL;
    HRESULT hr;

    hr = input_view(s, dev->device, (ID3D11Resource *)in->data[0], &src);
    if (SUCCEEDED(hr))
        hr = output_views(s, dev->device, (ID3D11Resource *)out->data[0], &dst);
    if (FAILED(hr)) {
        av_log(ctx, AV_LOG_ERROR, "D3D11 texture view: %08lx\n", hr);
        return AVERROR_EXTERNAL;
    }
    dev->lock(dev->lock_ctx);
    // ddagrab may have just rendered the cursor into the input texture.
    ID3D11DeviceContext_OMSetRenderTargets(dc, 0, NULL, NULL);
    ID3D11DeviceContext_CSSetShader(dc, s->shader, NULL, 0);
    ID3D11DeviceContext_CSSetShaderResources(dc, 0, 1, &src);
    ID3D11DeviceContext_CSSetUnorderedAccessViews(dc, 0, 2, dst->planes, NULL);
    ID3D11DeviceContext_Dispatch(dc, (in->width + 15) / 16, (in->height + 15) / 16, 1);
    ID3D11DeviceContext_CSSetUnorderedAccessViews(dc, 0, 2, none, NULL);
    ID3D11DeviceContext_CSSetShaderResources(dc, 0, 1, &empty);
    ID3D11DeviceContext_CSSetShader(dc, NULL, NULL, 0);
    dev->unlock(dev->lock_ctx);
    return 0;
}

static int filter_frame(AVFilterLink *link, AVFrame *in)
{
    AVFilterContext *ctx = link->dst;
    XivContext *s = ctx->priv;
    AVFilterLink *ol = ctx->outputs[0];
    AVFrame *out = NULL;
    int ret = AVERROR(EINVAL);

    if (!in->buf[0] || !in->data[0] || in->data[1] ||
        in->width != ol->w || in->height != ol->h)
        goto fail;

    // ddagrab only references the same buffer when it duplicates a frame.
    // Pin it until the next input arrives to prevent pool/address reuse.
    if (!s->source || s->source->buffer != in->buf[0]->buffer) {
        av_buffer_unref(&s->source);
        av_frame_unref(s->nv12);
        ret = av_hwframe_get_buffer(s->pool, s->nv12, 0);
        if (ret < 0)
            goto fail;
        ret = convert(ctx, in, s->nv12);
        if (ret < 0)
            goto fail;
        // Download only new NV12 images when the display and encoder are
        // on different adapters. Keep both hardware paths entirely on GPU.
        if (s->mode == XIV_HYBRID) {
            av_frame_free(&s->download);
            s->download = ff_get_video_buffer(ol, ol->w, ol->h);
            if (!s->download) {
                ret = AVERROR(ENOMEM);
                goto fail;
            }
            ret = av_hwframe_transfer_data(s->download, s->nv12, 0);
            if (ret < 0) {
                av_log(ctx, AV_LOG_ERROR, "NV12 readback failed: %d\n", ret);
                goto fail;
            }
        }
        s->source = av_buffer_ref(in->buf[0]);
        if (!s->source) {
            ret = AVERROR(ENOMEM);
            goto fail;
        }
        s->converted++;
    } else {
        s->repeated++;
    }

    // Only the pixels are reused. Keep timestamps and properties of this input.
    out = av_frame_clone(s->download ? s->download : s->nv12);
    if (!out) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    ret = av_frame_copy_props(out, in);
    if (ret < 0)
        goto fail;
    out->colorspace = ol->colorspace;
    out->color_range = ol->color_range;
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
    .p.priv_class   = &xiv_nv12_class,
    .uninit         = uninit,
    FILTER_INPUTS(inputs),
    FILTER_OUTPUTS(outputs),
    FILTER_QUERY_FUNC2(query_formats),
    .flags_internal = FF_FILTER_FLAG_HWFRAME_AWARE,
};
