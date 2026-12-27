// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#pragma once
#include <d3dcompiler.h>
#include "color.h"

// The video processor handles ordinary single-view playback. The shader
// path is for mixed desktop updates and AVC444, whose auxiliary samples
// must not be color-converted by a video processor.
struct ShaderCanvas {
    ComPtr<ID3D11Device1> device;
    ComPtr<ID3D11DeviceContext1> context;
    ComPtr<ID3D11VertexShader> vs;
    ComPtr<ID3D11PixelShader> ps;
    ComPtr<ID3D11Buffer> constants;
    struct Planes {
        ComPtr<ID3D11Texture2D> sampleable;
        ComPtr<ID3D11ShaderResourceView> y,uv;
        UINT width=0,height=0;
    } views[2];
    struct Params { int x,y,mode,width,wide,hd,pad[2]; };

    bool init(ID3D11Device *d) {
        if (device.Get()==d) return constants!=nullptr;
        *this=ShaderCanvas{};
        if (FAILED(d->QueryInterface(IID_PPV_ARGS(&device)))) return false;
        device->GetImmediateContext1(&context);
        HMODULE lib=LoadLibraryExW(L"d3dcompiler_47.dll",nullptr,LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!lib) return false;
        auto compile=reinterpret_cast<decltype(&D3DCompile)>(GetProcAddress(lib,"D3DCompile"));
        static const char source[]=
            "cbuffer Args:register(b0){int2 offset;int mode,width,wide,hd;};"
            "Texture2D<float> Y:register(t0),AY:register(t2);"
            "Texture2D<float2> UV:register(t1),AC:register(t3);"
            "int mainY(int2 p){return int(round(Y.Load(int3(p,0))*255));}"
            "int2 mainUV(int2 p){return int2(round(UV.Load(int3(p,0))*255));}"
            "int auxY(int2 p){return int(round(AY.Load(int3(p,0))*255));}"
            "int2 auxUV(int2 p){return int2(round(AC.Load(int3(p,0))*255));}"
            DESKTOP_COLOR
            "float4 vertex(uint index:SV_VertexID):SV_Position{"
            "return float4(index==1?3:-1,index==2?3:-1,0,1);}"
            "float4 pixel(float4 pos:SV_Position):SV_Target{"
            "return convertVideo(int2(pos.xy)+offset,mode,width,wide,hd);}";
        ComPtr<ID3DBlob> a,b;
        bool ok=compile &&
            SUCCEEDED(compile(source,sizeof(source)-1,nullptr,nullptr,nullptr,"vertex","vs_5_0",0,0,&a,nullptr)) &&
            SUCCEEDED(compile(source,sizeof(source)-1,nullptr,nullptr,nullptr,"pixel","ps_5_0",0,0,&b,nullptr)) &&
            SUCCEEDED(d->CreateVertexShader(a->GetBufferPointer(),a->GetBufferSize(),nullptr,&vs)) &&
            SUCCEEDED(d->CreatePixelShader(b->GetBufferPointer(),b->GetBufferSize(),nullptr,&ps));
        a.Reset();b.Reset();
        FreeLibrary(lib);
        if (!ok) return false;
        D3D11_BUFFER_DESC cb={};
        cb.BindFlags=D3D11_BIND_CONSTANT_BUFFER;
        cb.ByteWidth=sizeof(Params);
        return SUCCEEDED(d->CreateBuffer(&cb,nullptr,&constants));
    }

    bool bind(Video *v,UINT n,ID3D11ShaderResourceView **resources) {
        ComPtr<ID3D11Device> d;
        v->texture->GetDevice(&d);
        if (device.Get()!=d.Get()) return false;
        D3D11_TEXTURE2D_DESC td={};
        v->texture->GetDesc(&td);
        Planes &s=views[n];
        // MF decoder arrays are not shader-readable. Keep reusable one-slice
        // NV12 textures, never stage or map either plane on the CPU.
        if (s.width!=td.Width || s.height!=td.Height) {
            s=Planes{};
            td.ArraySize=1;
            td.BindFlags=D3D11_BIND_SHADER_RESOURCE;
            td.MiscFlags=td.CPUAccessFlags=0;
            if (FAILED(d->CreateTexture2D(&td,nullptr,&s.sampleable))) return false;
            D3D11_SHADER_RESOURCE_VIEW_DESC sd={};
            sd.ViewDimension=D3D11_SRV_DIMENSION_TEXTURE2D;
            sd.Texture2D.MipLevels=1;
            sd.Format=DXGI_FORMAT_R8_UNORM;
            if (FAILED(d->CreateShaderResourceView(s.sampleable.Get(),&sd,&s.y))) return false;
            sd.Format=DXGI_FORMAT_R8G8_UNORM;
            if (FAILED(d->CreateShaderResourceView(s.sampleable.Get(),&sd,&s.uv))) return false;
            s.width=td.Width;s.height=td.Height;
        }
        context->CopySubresourceRegion(s.sampleable.Get(),0,0,0,0,v->texture.Get(),v->index,nullptr);
        resources[2*n]=s.y.Get();resources[2*n+1]=s.uv.Get();
        return true;
    }

    bool render(HANDLE target,const ot_layer *layers,size_t count) {
        ComPtr<ID3D11Device> d;
        for (size_t i=0;i<count;i++) if (layers[i].sample) {
            static_cast<Video*>(layers[i].sample)->texture->GetDevice(&d);break;
        }
        if (!d || !init(d.Get())) return false;
        ComPtr<ID3D11Texture2D> dst;
        ComPtr<ID3D11RenderTargetView> output;
        ComPtr<IDXGIKeyedMutex> key;
        if (FAILED(device->OpenSharedResource1(target,IID_PPV_ARGS(&dst))) ||
            FAILED(dst.As(&key)) || FAILED(device->CreateRenderTargetView(dst.Get(),nullptr,&output)) ||
            key->AcquireSync(0,0)!=S_OK) return false;
        context->IASetInputLayout(nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vs.Get(),nullptr,0);
        context->PSSetShader(ps.Get(),nullptr,0);
        context->PSSetConstantBuffers(0,1,constants.GetAddressOf());
        bool ok=true;
        Video *last=nullptr,*aux=nullptr;
        ID3D11ShaderResourceView *resources[4]={};
        for (size_t i=0;i<count;i++) {
            const ot_layer &r=layers[i];
            if (r.pixels) {
                D3D11_BOX box={r.x,r.y,0,r.x+r.width,r.y+r.height,1};
                context->UpdateSubresource(dst.Get(),0,&box,r.pixels+r.sy*r.stride+r.sx*4,r.stride,0);
            } else if (!r.sample) {
                D3D11_RECT rect={LONG(r.x),LONG(r.y),LONG(r.x+r.width),LONG(r.y+r.height)};
                float color[]={((r.bgra>>16)&255)/255.f,((r.bgra>>8)&255)/255.f,(r.bgra&255)/255.f,1};
                context->ClearView(output.Get(),color,&rect,1);
            } else {
                auto v=static_cast<Video*>(r.sample);
                auto a=static_cast<Video*>(r.aux);
                if ((last!=v && !bind(v,0,resources)) || (a && a!=aux && !bind(a,1,resources))) {
                    ok=false;break;
                }
                last=v;aux=a;
                Params p={int(r.sx)-int(r.x),int(r.sy)-int(r.y),int(r.mode),int(v->width),v->full,v->hd,{}};
                context->UpdateSubresource(constants.Get(),0,nullptr,&p,0,0);
                D3D11_VIEWPORT vp={float(r.x),float(r.y),float(r.width),float(r.height),0,1};
                context->RSSetViewports(1,&vp);
                context->OMSetRenderTargets(1,output.GetAddressOf(),nullptr);
                context->PSSetShaderResources(0,4,resources);
                context->Draw(3,0);
                context->OMSetRenderTargets(0,nullptr,nullptr);
                ID3D11ShaderResourceView *none[4]={};
                context->PSSetShaderResources(0,4,none);
            }
        }
        return key->ReleaseSync(0)==S_OK && ok && SUCCEEDED(device->GetDeviceRemovedReason());
    }
};
