// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#pragma once
// Shared shader body for GLSL ES and HLSL. Plane accessors always return
// full 8-bit integers; AVC444 packs luma and chroma, not RGB video.
#define DESKTOP_COLOR \
"int2 secondary(int2 p,int mode,int width){\n" \
" if(mode==2){if((p.y&1)==0)return auxUV(p/2);\n" \
" int row=(p.y/16)*16+(p.y%16)/2;\n" \
" return int2(auxY(int2(p.x,row)),auxY(int2(p.x,row+8)));}\n" \
" if((p.x&1)==1)return int2(auxY(int2(p.x/2,p.y)),auxY(int2(p.x/2+width/2,p.y)));\n" \
" int j=(p.x/2)%2;int2 q=int2(p.x/4,p.y/2);\n" \
" return int2(auxUV(q)[j],auxUV(q+int2(width/4,0))[j]);}\n" \
"float4 convertVideo(int2 p,int mode,int width,int wide,int hd){\n" \
" int y=mainY(p); int2 c=mainUV(p/2);\n" \
" if(mode>=2){int2 q=p/2*2;\n" \
" if(p.x!=q.x||p.y!=q.y)c=secondary(p,mode,width);\n" \
" else {int2 v=clamp(c*4-secondary(q+int2(1,0),mode,width)-secondary(q+int2(0,1),mode,width)" \
" -secondary(q+int2(1,1),mode,width),int2(0,0),int2(255,255));\n" \
" if(abs(v.x-c.x)>=30)c.x=v.x;if(abs(v.y-c.y)>=30)c.y=v.y;}}\n" \
" c-=int2(128,128);if(mode!=0){int l=y*256;\n" \
" int3 rgb=int3(l+403*c.y,l-48*c.x-120*c.y,l+475*c.x)>>8;\n" \
" return float4(clamp(float3(rgb)/255.0,0.0,1.0),1.0);}\n" \
" float v=wide!=0?float(y)/255.0:(float(y)-16.0)/219.0;float2 uv=float2(c)/(wide!=0?255.0:224.0);\n" \
" float3 rgb=hd!=0?float3(1.5748*uv.y,-0.187324*uv.x-0.468124*uv.y,1.8556*uv.x):" \
" float3(1.402*uv.y,-0.344136*uv.x-0.714136*uv.y,1.772*uv.x);\n" \
" return float4(clamp(rgb+v,0.0,1.0),1.0);}\n"
