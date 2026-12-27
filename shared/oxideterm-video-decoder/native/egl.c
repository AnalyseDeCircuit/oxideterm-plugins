// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
// Optional EGL/GLES path for linear NV12 dma-bufs. Keep the base helper
// runnable on Linux without EGL headers, a display server or GPU drivers.
#include "frame.h"
#include "color.h"
#include <dlfcn.h>
#include <pthread.h>
typedef void *P;
typedef unsigned u;
typedef struct { int fd,w,h,offset[2],pitch[2],full,hd; } Dma;
static P (*eglGetPlatformDisplay)(u,P,const intptr_t*);
static int (*eglInitialize)(P,int*,int*);
static int (*eglChooseConfig)(P,const int*,P*,int,int*);
static P (*eglCreateContext)(P,P,P,const int*);
static int (*eglMakeCurrent)(P,P,P,P);
static P (*eglGetProcAddress)(const char*);
static u (*glCreateProgram)(void);
static u (*glCreateShader)(u);
static void (*glShaderSource)(u,int,const char**,const int*);
static void (*glCompileShader)(u);
static void (*glAttachShader)(u,u);
static void (*glDeleteShader)(u);
static void (*glLinkProgram)(u);
static void (*glUseProgram)(u);
static void (*glGetProgramiv)(u,u,int*);
static void (*glGenTextures)(int,u*);
static void (*glBindTexture)(u,u);
static void (*glTexParameteri)(u,u,int);
static void (*glGenFramebuffers)(int,u*);
static void (*glBindFramebuffer)(u,u);
static void (*glFramebufferTexture2D)(u,u,u,u,int);
static u (*glCheckFramebufferStatus)(u);
static void (*glDeleteFramebuffers)(int,u*);
static void (*glDeleteTextures)(int,u*);
static void (*glDrawArrays)(u,int,int);
static void (*glViewport)(int,int,int,int);
static void (*glUniform4i)(int,int,int,int,int);
static void (*glUniform1i)(int,int);
static void (*glActiveTexture)(u);
static void (*glPixelStorei)(u,int);
static void (*glTexImage2D)(u,int,int,int,int,int,u,u,const void*);
static void (*glClearColor)(float,float,float,float);
static void (*glClear)(u);
static void (*glEnable)(u);
static void (*glDisable)(u);
static void (*glScissor)(int,int,int,int);
static int (*glGetUniformLocation)(u,const char*);
static void (*glFinish)(void);
static u (*glGetError)(void);
static P (*createImage)(P,P,u,P,const int*);
static int (*destroyImage)(P,P);
static void (*bindImage)(u,P);
static P display,context;
static u program;
static int crop,params;
static pthread_once_t once=PTHREAD_ONCE_INIT;
static pthread_mutex_t gate=PTHREAD_MUTEX_INITIALIZER;

static void shader(u type,const char *text) {
    u id=glCreateShader(type);
    glShaderSource(id,1,&text,NULL);
    glCompileShader(id);
    glAttachShader(program,id);
    glDeleteShader(id);
}
static void init(void) {
    P egl=dlopen("libEGL.so.1",RTLD_NOW|RTLD_LOCAL);
    P gl=dlopen("libGLESv2.so.2",RTLD_NOW|RTLD_LOCAL);
    if (!egl || !gl) return;
#define LOAD(l,n) if (!(n=dlsym(l,#n))) return
    LOAD(egl,eglGetPlatformDisplay);
    LOAD(egl,eglInitialize);
    LOAD(egl,eglChooseConfig);
    LOAD(egl,eglCreateContext);
    LOAD(egl,eglMakeCurrent);
    LOAD(egl,eglGetProcAddress);
    LOAD(gl,glCreateProgram);
    LOAD(gl,glCreateShader);
    LOAD(gl,glShaderSource);
    LOAD(gl,glCompileShader);
    LOAD(gl,glAttachShader);
    LOAD(gl,glDeleteShader);
    LOAD(gl,glLinkProgram);
    LOAD(gl,glUseProgram);
    LOAD(gl,glGetProgramiv);
    LOAD(gl,glGenTextures);
    LOAD(gl,glBindTexture);
    LOAD(gl,glTexParameteri);
    LOAD(gl,glGenFramebuffers);
    LOAD(gl,glBindFramebuffer);
    LOAD(gl,glFramebufferTexture2D);
    LOAD(gl,glCheckFramebufferStatus);
    LOAD(gl,glDeleteFramebuffers);
    LOAD(gl,glDeleteTextures);
    LOAD(gl,glDrawArrays);
    LOAD(gl,glViewport);
    LOAD(gl,glUniform4i);
    LOAD(gl,glUniform1i);
    LOAD(gl,glActiveTexture);
    LOAD(gl,glPixelStorei);
    LOAD(gl,glTexImage2D);
    LOAD(gl,glClearColor);
    LOAD(gl,glClear);
    LOAD(gl,glEnable);
    LOAD(gl,glDisable);
    LOAD(gl,glScissor);
    LOAD(gl,glGetUniformLocation);
    LOAD(gl,glFinish);
    LOAD(gl,glGetError);
    createImage=eglGetProcAddress("eglCreateImageKHR");
    destroyImage=eglGetProcAddress("eglDestroyImageKHR");
    bindImage=eglGetProcAddress("glEGLImageTargetTexture2DOES");
    if (!createImage || !destroyImage || !bindImage) return;
    display=eglGetPlatformDisplay(0x31DD,NULL,NULL); // EGL_PLATFORM_SURFACELESS_MESA
    if (!display || !eglInitialize(display,NULL,NULL)) return;
    int cfg[]={0x3033,1,0x3040,0x40,0x3038},ver[]={0x3098,3,0x3038},n=0;
    P config=NULL;
    if (!eglChooseConfig(display,cfg,&config,1,&n) || !n) return;
    context=eglCreateContext(display,config,NULL,ver);
    if (!context || !eglMakeCurrent(display,NULL,NULL,context)) return;
    program=glCreateProgram();
    shader(0x8B31,"#version 300 es\nvoid main(){"
        "vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.-1.,0.,1.);}");
    shader(0x8B30,"#version 300 es\nprecision highp float;precision highp int;\n"
        "#define int2 ivec2\n#define int3 ivec3\n#define float2 vec2\n#define float3 vec3\n#define float4 vec4\n"
        "uniform highp sampler2D y,uv,ay,ac;uniform ivec4 region,params;out vec4 col;\n"
        "int mainY(ivec2 p){return int(round(texelFetch(y,p,0).r*255.0));}"
        "ivec2 mainUV(ivec2 p){return ivec2(round(texelFetch(uv,p,0).rg*255.0));}"
        "int auxY(ivec2 p){return int(round(texelFetch(ay,p,0).r*255.0));}"
        "ivec2 auxUV(ivec2 p){return ivec2(round(texelFetch(ac,p,0).rg*255.0));}\n"
        DESKTOP_COLOR
        "void main(){ivec2 p=ivec2(gl_FragCoord.xy)-region.xy+region.zw;"
        "col=params.x<0?vec4(texelFetch(y,p,0).bgr,1.0):convertVideo(p,params.x,params.y,params.z,params.w);}");
    glLinkProgram(program);
    int linked=0;
    glGetProgramiv(program,0x8B82,&linked);
    if (linked) {
        glUseProgram(program);
        crop=glGetUniformLocation(program,"region");
        params=glGetUniformLocation(program,"params");
        const char *names[]={"y","uv","ay","ac"};
        for(int i=0;i<4;i++) glUniform1i(glGetUniformLocation(program,names[i]),i);
        glDisable(0xBD0); // dithering changes exact desktop colors
    } else program=0;
    eglMakeCurrent(display,NULL,NULL,NULL);
}
static int import(const int *attrs,u target,u *tex) {
    P image=createImage(display,NULL,0x3270,NULL,attrs);
    if (!image) return 0;
    glGenTextures(1,tex);
    glBindTexture(target,*tex);
    glTexParameteri(target,0x2800,0x2600);
    glTexParameteri(target,0x2801,0x2600);
    bindImage(target,image);
    destroyImage(display,image);
    return glGetError()==0;
}
static int planes(Dma *d,int unit,u *textures) {
    // The legacy NV12 caps exclude tiled DMA_DRM. Import each plane as
    // unorm, leaving the integer RDP chroma values untouched.
    for(int i=0;i<2;i++) {
        int a[]={0x3057,i?(d->w+1)/2:d->w,0x3056,i?(d->h+1)/2:d->h,
            0x3271,i?0x38385247:0x20203852,0x3272,d->fd,
            0x3273,d->offset[i],0x3274,d->pitch[i],0x3038};
        glActiveTexture(0x84c0+unit+i);
        if (!import(a,0xde1,textures+unit+i)) return 0;
    }
    return 1;
}
int ot_render(void *target,uint32_t w,uint32_t h,const ot_layer *layers,size_t count) {
    pthread_once(&once,init);
    if (!program || !count) return 0;
    pthread_mutex_lock(&gate);
    int ok=0;
    u dst=0,fb=0,src[4]={0};
    if (!eglMakeCurrent(display,NULL,NULL,context)) goto done;
    // DRM_FORMAT_ARGB8888 is BGRA in memory. Output row 0 is desktop row 0.
    int out[]={0x3057,(int)w,0x3056,(int)h,0x3271,0x34325241,0x3272,(int)(intptr_t)target,
        0x3273,0,0x3274,(int)w*4,0x3038};
    glActiveTexture(0x84c0);
    if (!import(out,0xde1,&dst)) goto release;
    glGenFramebuffers(1,&fb);
    glBindFramebuffer(0x8D40,fb);
    glFramebufferTexture2D(0x8D40,0x8CE0,0xde1,dst,0);
    if (glCheckFramebufferStatus(0x8D40)!=0x8CD5) goto release;
    for (size_t i=0;i<count;i++){
        const ot_layer *l=layers+i;
        Dma *d=l->sample;
        glViewport(l->x,l->y,l->width,l->height);
        if (d) {
            if (!planes(d,0,src) || (l->aux && !planes(l->aux,2,src))) goto release;
            glUniform4i(params,l->mode,d->w,d->full,d->hd);
            glUniform4i(crop,l->x,l->y,l->sx,l->sy);
        } else if (l->pixels) {
            glActiveTexture(0x84c0);
            glGenTextures(1,src);
            glBindTexture(0xde1,src[0]);
            glTexParameteri(0xde1,0x2801,0x2600);
            glPixelStorei(0xcf2,l->stride/4);
            glTexImage2D(0xde1,0,0x1908,l->width,l->height,0,0x1908,0x1401,
                l->pixels+l->stride*l->sy+l->sx*4);
            glPixelStorei(0xcf2,0);
            glUniform4i(params,-1,0,0,0);
            glUniform4i(crop,l->x,l->y,0,0);
        } else {
            glEnable(0xc11);
            glScissor(l->x,l->y,l->width,l->height);
            glClearColor(((l->bgra>>16)&255)/255.f,((l->bgra>>8)&255)/255.f,(l->bgra&255)/255.f,1);
            glClear(0x4000);
            glDisable(0xc11);
            continue;
        }
        glDrawArrays(4,0,3);
        glDeleteTextures(4,src);
        for(int k=0;k<4;k++)src[k]=0;
    }
    ok=1;
release:
    // An aborted batch can also have writes in flight. Never recycle its
    // destination until all writes are visible to the Vulkan consumer.
    glFinish();
    if (glGetError()) ok=0;
    glDeleteTextures(4,src);
    if (fb) glDeleteFramebuffers(1,&fb);
    if (dst) glDeleteTextures(1,&dst);
    eglMakeCurrent(display,NULL,NULL,NULL);
done:
    pthread_mutex_unlock(&gate);
    return ok;
}
