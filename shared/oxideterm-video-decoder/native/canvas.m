// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#import <Metal/Metal.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import "frame.h"

// No CIImage intermediate. IOSurface views and samples stay retained by the
// caller until the command buffer finishes, including on a mode switch.
static id<MTLDevice> device;
static id<MTLCommandQueue> queue;
static id<MTLComputePipelineState> program;
static id<MTLTexture> unusedPlane;
static MTLStorageMode cpuVisibleMode(void) {
#if defined(__x86_64__)
    if (!device.hasUnifiedMemory) return MTLStorageModeManaged;
#endif
    return MTLStorageModeShared;
}
static NSString *const source =
@"#include <metal_stdlib>\n"
"using namespace metal;\n"
"struct Args {uint2 dst, size, src; uint full, hd, fill, color, mode, padding;};\n"
"int2 sampleUV(texture2d<float,access::read> t,uint2 p){return int2(round(t.read(p).rg*255.f));}"
"int2 side(texture2d<float,access::read> a,uint2 p,uint dx){"
"return int2(round(float2(a.read(p).r,a.read(uint2(p.x+dx,p.y)).r)*255.f));}"
"kernel void compose(texture2d<float,access::write> out [[texture(0)]],"
"texture2d<float,access::read> y [[texture(1)]], texture2d<float,access::read> uv [[texture(2)]],"
"texture2d<float,access::read> ay [[texture(3)]],texture2d<float,access::read> ac [[texture(4)]],"
"constant Args& a [[buffer(0)]], uint2 p [[thread_position_in_grid]]){"
" if(any(p >= a.size))return;"
" if(a.fill){ uint c=a.color;out.write(float4(float3((c>>16)&255,(c>>8)&255,c&255)/255.,1.),a.dst+p);return;}"
" uint2 s=a.src+p;"
" if(a.mode){"
" int l=int(round(y.read(s).r*255.f))*256;int2 c=sampleUV(uv,s/2);"
" if(a.mode>1){uint2 q=(s/2)*2;int2 r,b,d;"
" if(a.mode==2){r=sampleUV(ac,q/2);uint k=q.y/16*16+q.y%16/2;"
" b=int2(round(float2(ay.read(uint2(q.x,k)).r,ay.read(uint2(q.x,k+8)).r)*255.f));"
" d=int2(round(float2(ay.read(uint2(q.x+1,k)).r,ay.read(uint2(q.x+1,k+8)).r)*255.f));"
" }else{uint w=ay.get_width();r=side(ay,uint2(q.x/2,q.y),w/2);"
" d=side(ay,uint2(q.x/2,q.y+1),w/2);uint i=q.x/4;uint j=(q.x/2)%2;"
" b=int2(sampleUV(ac,uint2(i,q.y/2))[j],sampleUV(ac,uint2(i+w/4,q.y/2))[j]);}"
" int2 inv=clamp(c*4-r-b-d,int2(0),int2(255));"
" c=select(inv,c,abs(inv-c)<int2(30));"
" if(s.y%2)c=(s.x%2)?d:b;else if(s.x%2)c=r;}"
" c-=128;int3 rgb=(l+int3(403*c.y,-48*c.x-120*c.y,475*c.x))>>8;"
" out.write(float4(saturate(float3(rgb)/255.f),1.),a.dst+p);return;}"
" float l=y.read(s).r; float2 c=uv.read(s/2).rg-128.f/255.f;"
" if(!a.full){l=(l-16.f/255.f)*(255.f/219.f); c*=255.f/224.f;}"
" float3 rgb=l+(a.hd?float3(1.5748*c.y,-0.187324*c.x-0.468124*c.y,1.8556*c.x):"
" float3(1.402*c.y,-0.344136*c.x-0.714136*c.y,1.772*c.x));"
" out.write(float4(saturate(rgb),1.),a.dst+p);}";
static id<MTLTexture> view(CVPixelBufferRef b, size_t plane, MTLPixelFormat fmt, BOOL dst) {
    IOSurfaceRef io = CVPixelBufferGetIOSurface(b);
    if (!io) return nil;
    MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt
        width:dst ? CVPixelBufferGetWidth(b) : CVPixelBufferGetWidthOfPlane(b,plane)
        height:dst ? CVPixelBufferGetHeight(b) : CVPixelBufferGetHeightOfPlane(b,plane)
        mipmapped:NO];
    desc.usage = dst ? (MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead) : MTLTextureUsageShaderRead;
    desc.storageMode = cpuVisibleMode();
    return [device newTextureWithDescriptor:desc iosurface:io plane:plane];
}

int ot_render(void *target,uint32_t w,uint32_t h,const ot_layer *layers,size_t count) {
    @autoreleasepool {
        static dispatch_once_t once;
        dispatch_once(&once, ^{
            device=MTLCreateSystemDefaultDevice();
            queue=[device newCommandQueue];
            unusedPlane=[device newTextureWithDescriptor:[MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR8Unorm width:1 height:1 mipmapped:NO]];
            NSError *problem=nil;
            id<MTLLibrary> library=[device newLibraryWithSource:source options:nil error:&problem];
            id<MTLFunction> fn=[library newFunctionWithName:@"compose"];
            if (fn) program=[device newComputePipelineStateWithFunction:fn error:&problem];
            if (!program && problem) {
                // Only compiler diagnostics about the built-in kernel, never driver frame data.
                fprintf(stderr,"Metal desktop kernel unavailable: %s\n",problem.localizedDescription.UTF8String);
            }
        });
        if (!program || !queue || !count) return 0;
        id<MTLTexture> dst=view(target,0,MTLPixelFormatBGRA8Unorm,YES);
        if (!dst || dst.width!=w || dst.height!=h) return 0;
        id<MTLCommandBuffer> cmd=[queue commandBuffer];
        if (!cmd) return 0;
        for (size_t i=0;i<count;i++) {
            const ot_layer *r=layers+i;
            if (r->pixels) {
                MTLTextureDescriptor *d=[MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                    width:r->width height:r->height mipmapped:NO];
                d.storageMode=cpuVisibleMode();
                id<MTLTexture> src=[device newTextureWithDescriptor:d];
                if (!src) return 0;
                [src replaceRegion:MTLRegionMake2D(0,0,r->width,r->height) mipmapLevel:0
                    withBytes:r->pixels+r->sy*r->stride+r->sx*4 bytesPerRow:r->stride];
                id<MTLBlitCommandEncoder> blit=[cmd blitCommandEncoder];
                if (!blit) return 0;
                [blit copyFromTexture:src sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0,0,0)
                    sourceSize:MTLSizeMake(r->width,r->height,1) toTexture:dst destinationSlice:0
                    destinationLevel:0 destinationOrigin:MTLOriginMake(r->x,r->y,0)];
                [blit endEncoding];
                continue;
            }
            CVPixelBufferRef b=r->sample;
            id<MTLTexture> y=b?view(b,0,MTLPixelFormatR8Unorm,NO):unusedPlane;
            id<MTLTexture> uv=b?view(b,1,MTLPixelFormatRG8Unorm,NO):unusedPlane;
            id<MTLTexture> ay=r->aux?view(r->aux,0,MTLPixelFormatR8Unorm,NO):y;
            id<MTLTexture> ac=r->aux?view(r->aux,1,MTLPixelFormatRG8Unorm,NO):uv;
            if (!y || !uv || !ay || !ac) return 0;
            CFTypeRef matrix=b?CVBufferCopyAttachment(b,kCVImageBufferYCbCrMatrixKey,NULL):NULL;
            uint32_t args[]={r->x,r->y,r->width,r->height,r->sx,r->sy,
                b && CVPixelBufferGetPixelFormatType(b)==kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                matrix && CFEqual(matrix,kCVImageBufferYCbCrMatrix_ITU_R_709_2),!b,r->bgra,r->mode,0};
            if (matrix) CFRelease(matrix);
            id<MTLComputeCommandEncoder> enc=[cmd computeCommandEncoder];
            if (!enc) return 0;
            [enc setComputePipelineState:program];
            [enc setTexture:dst atIndex:0];
            [enc setTexture:y atIndex:1];
            [enc setTexture:uv atIndex:2];
            [enc setTexture:ay atIndex:3];
            [enc setTexture:ac atIndex:4];
            [enc setBytes:args length:sizeof(args) atIndex:0];
            [enc dispatchThreadgroups:MTLSizeMake((r->width+15)/16,(r->height+15)/16,1)
                threadsPerThreadgroup:MTLSizeMake(16,16,1)];
            [enc endEncoding];
        }
#if defined(__x86_64__)
        if (!device.hasUnifiedMemory) {
            id<MTLBlitCommandEncoder> sync=[cmd blitCommandEncoder];
            [sync synchronizeResource:dst];
            [sync endEncoding];
        }
#endif
        [cmd commit];
        [cmd waitUntilCompleted];
        return cmd.status==MTLCommandBufferStatusCompleted;
    }
}
