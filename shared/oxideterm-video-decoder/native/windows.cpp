// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#define NOMINMAX
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d10_1.h>
#include <d3d11_1.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mferror.h>
#include <mftransform.h>
#include <wmcodecdsp.h>
#include <wrl/client.h>
#include <memory>
#include <new>
#include "frame.h"

using Microsoft::WRL::ComPtr;
// Windows N and Server Core may lack Media Foundation entirely. Resolve
// mfplat only for a hardware candidate, never during helper startup.
struct MediaApi {
    HMODULE library = LoadLibraryExW(L"mfplat.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    template<class T> T load(const char *name) {
        return library ? reinterpret_cast<T>(GetProcAddress(library, name)) : nullptr;
    }
    decltype(&MFStartup) startup = load<decltype(&MFStartup)>("MFStartup");
    decltype(&MFShutdown) shutdown = load<decltype(&MFShutdown)>("MFShutdown");
    decltype(&MFCreateDXGIDeviceManager) manager = load<decltype(&MFCreateDXGIDeviceManager)>("MFCreateDXGIDeviceManager");
    decltype(&MFCreateMediaType) media_type = load<decltype(&MFCreateMediaType)>("MFCreateMediaType");
    decltype(&MFCreateSample) sample = load<decltype(&MFCreateSample)>("MFCreateSample");
    decltype(&MFCreateMemoryBuffer) buffer = load<decltype(&MFCreateMemoryBuffer)>("MFCreateMemoryBuffer");
    bool available() const {
        return startup && shutdown && manager && media_type && sample && buffer;
    }
    ~MediaApi() { if (library) FreeLibrary(library); }
};

// Retaining the MF sample, not just its texture, keeps the decoder from
// recycling an array slice while the desktop still references it.
struct Video {
    ComPtr<IMFSample> sample;
    ComPtr<ID3D11Texture2D> texture;
    UINT index;
    UINT width;
    bool full, hd;
};
struct Mapped {
    ComPtr<ID3D11Texture2D> staging;
    ComPtr<ID3D11DeviceContext> context;
};
struct Decoder {
    MediaApi api;
    bool com = false, mf = false;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<IMFDXGIDeviceManager> manager;
    ComPtr<IMFTransform> transform;
    UINT width = 0, height = 0;
    UINT range = 0, matrix = 0;
    LONGLONG time = 0;
    ~Decoder() {
        if (transform) {
            transform->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            transform->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        transform.Reset();
        manager.Reset();
        context.Reset();
        device.Reset();
        if (mf) api.shutdown();
        if (com) CoUninitialize();
    }
    bool start() {
        if (!api.available()) return false;
        HRESULT hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        com = SUCCEEDED(hr);
        if (!com && hr != RPC_E_CHANGED_MODE) return false;
        mf = SUCCEEDED(api.startup(MF_VERSION, MFSTARTUP_LITE));
        if (!mf || FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                nullptr, 0, D3D11_SDK_VERSION, &device, nullptr, &context))) return false;
        ComPtr<ID3D10Multithread> lock;
        if (FAILED(context.As(&lock))) return false;
        lock->SetMultithreadProtected(TRUE);
        ComPtr<ID3D11VideoDevice> video;
        if (FAILED(device.As(&video))) return false;
        BOOL supported = FALSE;
        if (FAILED(video->CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
                DXGI_FORMAT_NV12, &supported)) || !supported) return false;
        UINT token = 0;
        if (FAILED(api.manager(&token, &manager)) ||
            FAILED(manager->ResetDevice(device.Get(), token)) ||
            FAILED(CoCreateInstance(CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                IID_PPV_ARGS(&transform)))) return false;
        ComPtr<IMFAttributes> attrs;
        UINT32 aware = 0;
        if (FAILED(transform->GetAttributes(&attrs)) ||
            FAILED(attrs->GetUINT32(MF_SA_D3D11_AWARE, &aware)) || !aware) return false;
        attrs->SetUINT32(MF_LOW_LATENCY, TRUE);
        return SUCCEEDED(transform->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER,
            reinterpret_cast<ULONG_PTR>(manager.Get())));
    }
    bool output_type() {
        for (DWORD i = 0; i < 32; ++i) {
            ComPtr<IMFMediaType> type;
            if (FAILED(transform->GetOutputAvailableType(0, i, &type))) break;
            GUID fmt;
            if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &fmt)) || fmt != MFVideoFormat_NV12) continue;
            if (FAILED(transform->SetOutputType(0, type.Get(), 0))) continue;
            UINT64 dimensions = 0;
            if (FAILED(type->GetUINT64(MF_MT_FRAME_SIZE, &dimensions))) return false;
            width = UINT(dimensions >> 32); height = UINT(dimensions);
            type->GetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, &range);
            type->GetUINT32(MF_MT_YUV_MATRIX, &matrix);
            return true;
        }
        return false;
    }
    bool configure(UINT w, UINT h) {
        ComPtr<IMFMediaType> type;
        if (FAILED(api.media_type(&type)) ||
            FAILED(type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video)) ||
            FAILED(type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264))) return false;
        if (w && h) type->SetUINT64(MF_MT_FRAME_SIZE, (UINT64(w) << 32) | h);
        type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        if (FAILED(transform->SetInputType(0, type.Get(), 0)) || !output_type()) return false;
        return SUCCEEDED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0))
            && SUCCEEDED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0));
    }
    bool read(IMFSample *sample, ot_frame *out) {
        ComPtr<IMFMediaBuffer> buffer;
        ComPtr<IMFDXGIBuffer> dx;
        ComPtr<ID3D11Texture2D> texture;
        UINT index = 0;
        if (!sample || FAILED(sample->GetBufferByIndex(0, &buffer)) || FAILED(buffer.As(&dx)) ||
            FAILED(dx->GetResource(IID_PPV_ARGS(&texture))) || FAILED(dx->GetSubresourceIndex(&index))) return false;
        D3D11_TEXTURE2D_DESC desc = {};
        texture->GetDesc(&desc);
        // Software MFT output and unrelated GPU conversions do not count as hardware frames.
        if (!(desc.BindFlags & D3D11_BIND_DECODER) || desc.Format != DXGI_FORMAT_NV12 ||
            width == 0 || height == 0 || width > desc.Width || height > desc.Height ||
            uint64_t(desc.Width) * desc.Height > 33554432 || index >= desc.ArraySize) return false;
        auto video = new(std::nothrow) Video();
        if (!video) return false;
        video->sample=sample;
        video->texture=texture;
        video->index=index;
        video->width=width;
        video->full=range==MFNominalRange_0_255;
        video->hd=matrix==MFVideoTransferMatrix_BT709;
        out->owner=video;
        out->width=width; out->height=height;
        out->bt709 = matrix == MFVideoTransferMatrix_BT709;
        out->full_range = range == MFNominalRange_0_255;
        return true;
    }
};

int ot_supported(int codec) {
    if (codec != 1) return 0;
    Decoder probe;
    return probe.start();
}

void *ot_open(int codec, uint32_t w, uint32_t h, const uint8_t *, size_t, const uint8_t *, size_t) {
    std::unique_ptr<Decoder> d(new(std::nothrow) Decoder());
    if (codec != 1 || !d || !d->start() || !d->configure(w,h)) return nullptr;
    return d.release();
}

int ot_submit(void *raw, const uint8_t *data, size_t len, ot_frame *out) {
    Decoder *d = static_cast<Decoder *>(raw);
    ComPtr<IMFSample> sample;
    ComPtr<IMFMediaBuffer> buffer;
    BYTE *dst = nullptr;
    if (len > MAXDWORD || FAILED(d->api.sample(&sample)) ||
        FAILED(d->api.buffer(static_cast<DWORD>(len), &buffer)) ||
        FAILED(buffer->Lock(&dst, nullptr, nullptr))) return 0;
    memcpy(dst, data, len);
    buffer->Unlock();
    if (FAILED(buffer->SetCurrentLength(static_cast<DWORD>(len))) ||
        FAILED(sample->AddBuffer(buffer.Get()))) return 0;
    sample->SetSampleTime(d->time);
    sample->SetSampleDuration(166667);
    d->time += 166667;
    if (FAILED(d->transform->ProcessInput(0, sample.Get(), 0))) return 0;
    for (int i = 0; i < 3; ++i) {
        MFT_OUTPUT_DATA_BUFFER output = {};
        DWORD status = 0;
        HRESULT hr = d->transform->ProcessOutput(0, 1, &output, &status);
        if (output.pEvents) output.pEvents->Release();
        ComPtr<IMFSample> decoded;
        decoded.Attach(output.pSample);
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE && d->output_type()) continue;
        return SUCCEEDED(hr) && d->read(decoded.Get(), out);
    }
    return 0;
}

int ot_map(ot_frame *out) {
    auto v=static_cast<Video*>(out->owner);
    std::unique_ptr<Mapped> m(new(std::nothrow) Mapped());
    if (!m) return 0;
    ComPtr<ID3D11Device> device;
    v->texture->GetDevice(&device);
    device->GetImmediateContext(&m->context);
    D3D11_TEXTURE2D_DESC desc={};
    v->texture->GetDesc(&desc);
    desc.Usage=D3D11_USAGE_STAGING;
    desc.ArraySize=1;
    desc.BindFlags=desc.MiscFlags=0;
    desc.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
    if (FAILED(device->CreateTexture2D(&desc,nullptr,&m->staging))) return 0;
    m->context->CopySubresourceRegion(m->staging.Get(),0,0,0,0,v->texture.Get(),v->index,nullptr);
    D3D11_MAPPED_SUBRESOURCE map={};
    if (FAILED(m->context->Map(m->staging.Get(),0,D3D11_MAP_READ,0,&map))) return 0;
    out->y=static_cast<uint8_t*>(map.pData);
    out->uv=out->y+size_t(map.RowPitch)*desc.Height;
    out->y_pitch=out->uv_pitch=map.RowPitch;
    out->owner=m.release();
    return 1;
}
void ot_unmap(ot_frame *frame) {
    std::unique_ptr<Mapped> m(static_cast<Mapped*>(frame->owner));
    m->context->Unmap(m->staging.Get(),0);
}
void ot_release(ot_frame *frame) { delete static_cast<Video*>(frame->owner); }

struct Processor {
    ComPtr<ID3D11Device1> device;
    ComPtr<ID3D11VideoDevice> video;
    ComPtr<ID3D11VideoContext> context;
    ComPtr<ID3D11VideoProcessorEnumerator> modes;
    ComPtr<ID3D11VideoProcessor> processor;
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc={};
    bool prepare(Video *src,UINT w,UINT h) {
        ComPtr<ID3D11Device> d;
        src->texture->GetDevice(&d);
        D3D11_TEXTURE2D_DESC input={};
        src->texture->GetDesc(&input);
        if (processor && device.Get()==d.Get() && desc.InputWidth==input.Width &&
            desc.InputHeight==input.Height && desc.OutputWidth==w && desc.OutputHeight==h) return true;
        *this=Processor{};
        ComPtr<ID3D11DeviceContext> immediate;
        d->GetImmediateContext(&immediate);
        if (FAILED(d.As(&device)) || FAILED(d.As(&video)) || FAILED(immediate.As(&context))) return false;
        desc.InputFrameFormat=D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
        desc.InputFrameRate=desc.OutputFrameRate={60,1};
        desc.InputWidth=input.Width; desc.InputHeight=input.Height;
        desc.OutputWidth=w; desc.OutputHeight=h;
        desc.Usage=D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
        return SUCCEEDED(video->CreateVideoProcessorEnumerator(&desc,&modes)) &&
            SUCCEEDED(video->CreateVideoProcessor(modes.Get(),0,&processor));
    }
};

#include "composite.hpp"

int ot_render(void *target,uint32_t w,uint32_t h,const ot_layer *layers,size_t count) {
    if (count && (count>1 || layers[0].mode || !layers[0].sample || ((w|h)&1))) {
        static thread_local ShaderCanvas shader;
        return shader.render(target,layers,count);
    }
    // Stream rectangles must share the same decoder device; never map a
    // decoder texture on a second adapter to force an unsupported transfer.
    if (!count || count>16) return 0;
    static thread_local Processor p;
    auto first=static_cast<Video*>(layers[0].sample);
    if (!first || !p.prepare(first,w,h)) return 0;
    D3D11_VIDEO_PROCESSOR_CAPS caps={};
    if (FAILED(p.modes->GetVideoProcessorCaps(&caps)) || caps.MaxInputStreams<count) return 0;
    ComPtr<ID3D11Texture2D> dst;
    ComPtr<IDXGIKeyedMutex> key;
    if (FAILED(p.device->OpenSharedResource1(target,IID_PPV_ARGS(&dst))) || FAILED(dst.As(&key))) return 0;
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC od={};
    od.ViewDimension=D3D11_VPOV_DIMENSION_TEXTURE2D;
    ComPtr<ID3D11VideoProcessorOutputView> output;
    if (FAILED(p.video->CreateVideoProcessorOutputView(dst.Get(),p.modes.Get(),&od,&output))) return 0;
    ComPtr<ID3D11VideoProcessorInputView> inputs[16];
    D3D11_VIDEO_PROCESSOR_STREAM streams[16]={};
    for (UINT i=0;i<count;i++) {
        const auto &r=layers[i];
        auto src=static_cast<Video*>(r.sample);
        if (!src || r.aux || ((r.sx|r.sy|r.width|r.height)&1)) return 0;
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC id={};
        id.ViewDimension=D3D11_VPIV_DIMENSION_TEXTURE2D;
        id.Texture2D.ArraySlice=src->index;
        if (FAILED(p.video->CreateVideoProcessorInputView(src->texture.Get(),p.modes.Get(),&id,&inputs[i]))) return 0;
        RECT a={LONG(r.sx),LONG(r.sy),LONG(r.sx+r.width),LONG(r.sy+r.height)};
        RECT b={LONG(r.x),LONG(r.y),LONG(r.x+r.width),LONG(r.y+r.height)};
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE cs={};
        cs.YCbCr_Matrix=r.mode || src->hd;
        cs.Nominal_Range=(r.mode || src->full)?D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255:D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
        p.context->VideoProcessorSetStreamColorSpace(p.processor.Get(),i,&cs);
        p.context->VideoProcessorSetStreamSourceRect(p.processor.Get(),i,TRUE,&a);
        p.context->VideoProcessorSetStreamDestRect(p.processor.Get(),i,TRUE,&b);
        p.context->VideoProcessorSetStreamAutoProcessingMode(p.processor.Get(),i,FALSE);
        streams[i].Enable=TRUE; streams[i].pInputSurface=inputs[i].Get();
    }
    p.context->VideoProcessorSetOutputAlphaFillMode(p.processor.Get(),D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,0);
    if (key->AcquireSync(0,0)!=S_OK) return 0;
    HRESULT hr=p.context->VideoProcessorBlt(p.processor.Get(),output.Get(),0,UINT(count),streams);
    return key->ReleaseSync(0)==S_OK && SUCCEEDED(hr);
}
void ot_close(void *raw) { delete static_cast<Decoder *>(raw); }
