# In-sandbox hardware GL probe (EGL on the GBM render node, GL_RENDERER via ctypes). Run inside a Flatpak
# runtime with python3: flatpak run --filesystem=/tmp --command=python3 <app> /tmp/glprobe.py
# Proven 2026-12-05 on the laptop: "Mesa Intel(R) UHD Graphics 620 (KBL GT2)", not llvmpipe.
import ctypes as C, os
def L(n): return C.CDLL(n)
egl=L("libEGL.so.1"); gbm=L("libgbm.so.1")
egl.eglGetProcAddress.restype=C.c_void_p
fd=os.open("/dev/dri/renderD128",os.O_RDWR)
gbm.gbm_create_device.restype=C.c_void_p
dev=gbm.gbm_create_device(fd)
gp=C.CFUNCTYPE(C.c_void_p,C.c_uint,C.c_void_p,C.c_void_p)(egl.eglGetProcAddress(b"eglGetPlatformDisplayEXT"))
dpy=gp(0x31D7,dev,None)  # EGL_PLATFORM_GBM_KHR
egl.eglInitialize.argtypes=[C.c_void_p,C.c_void_p,C.c_void_p]
mj,mn=C.c_int(),C.c_int()
print("init",egl.eglInitialize(C.c_void_p(dpy),C.byref(mj),C.byref(mn)),mj.value,mn.value)
egl.eglQueryString.restype=C.c_char_p; egl.eglQueryString.argtypes=[C.c_void_p,C.c_int]
print("EGL_VENDOR",egl.eglQueryString(C.c_void_p(dpy),0x3053))
print("EGL_VERSION",egl.eglQueryString(C.c_void_p(dpy),0x3054))
egl.eglBindAPI(0x30A2)
cfgs=(C.c_void_p*1)(); n=C.c_int()
egl.eglChooseConfig.argtypes=[C.c_void_p,C.c_void_p,C.c_void_p,C.c_int,C.c_void_p]
attr=(C.c_int*5)(0x3040,0x40,0x3033,0x1,0x3038)  # RENDERABLE_TYPE GLES... use SURFACE_TYPE? 
attr=(C.c_int*5)(0x3040,0x8,0x3033,0,0x3038)  # RENDERABLE=OPENGL_BIT(8), SURFACE_TYPE=0
print("cfg",egl.eglChooseConfig(C.c_void_p(dpy),attr,cfgs,1,C.byref(n)),n.value)
egl.eglCreateContext.restype=C.c_void_p; egl.eglCreateContext.argtypes=[C.c_void_p,C.c_void_p,C.c_void_p,C.c_void_p]
ctx=egl.eglCreateContext(C.c_void_p(dpy),cfgs[0],None,None)
print("ctx",ctx,hex(egl.eglGetError()))
egl.eglMakeCurrent.argtypes=[C.c_void_p,C.c_void_p,C.c_void_p,C.c_void_p]
print("makecur",egl.eglMakeCurrent(C.c_void_p(dpy),None,None,C.c_void_p(ctx)))
gl=L("libOpenGL.so.0")
gl.glGetString.restype=C.c_char_p
for n,v in (("VENDOR",0x1F00),("RENDERER",0x1F01),("VERSION",0x1F02)): print("GL_"+n,gl.glGetString(v))
egl.eglGetError.restype=C.c_int
print("err",hex(egl.eglGetError()), "cur", egl.eglGetCurrentContext())
gl2=L("libGLESv2.so.2"); gl2.glGetString.restype=C.c_char_p
print("ES RENDERER", gl2.glGetString(0x1F01))
