//! GPU change detection with CUDA (see `crate::detect`): one kernel compares
//! a new captured frame with the previous one, 16×16 pixels per block, and
//! copies it over the previous one as it goes (no separate copy), so only
//! one cell byte per block and one hash per row of each 64 px tile column
//! come back to the CPU.
//!
//! The kernel is hand-written PTX, JIT-compiled by the driver for the GPU at
//! hand; CUDA is loaded with dlsym like the rest of the zero-copy path.

use std::ffi::{CStr, c_char, c_uint, c_void};
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_next::{self as ff, ffi};

use super::gpu::{CuCtx, CuResult, CuStream, Cuda};
use crate::capture::Frame;
use crate::detect::Backend;
use crate::encode::MASK_CELL;

// The kernel's 16×16 blocks are the encoder's region cells.
const _: () = assert!(MASK_CELL == 16);

type CuModule = *mut c_void;
type CuFunction = *mut c_void;

/// `CUjit_option` values for the JIT's error log.
const CU_JIT_ERROR_LOG_BUFFER: c_uint = 5;
const CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES: c_uint = 6;

struct Api {
  module_load_data_ex: unsafe extern "C" fn(
    *mut CuModule,
    *const c_void,
    c_uint,
    *mut c_uint,
    *mut *mut c_void
  ) -> CuResult,
  module_get_function: unsafe extern "C" fn(*mut CuFunction, CuModule, *const c_char) -> CuResult,
  module_unload: unsafe extern "C" fn(CuModule) -> CuResult,
  #[allow(clippy::type_complexity)]
  launch_kernel: unsafe extern "C" fn(
    CuFunction,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    CuStream,
    *mut *mut c_void,
    *mut *mut c_void
  ) -> CuResult,
  mem_alloc: unsafe extern "C" fn(*mut u64, usize) -> CuResult,
  mem_alloc_pitch: unsafe extern "C" fn(*mut u64, *mut usize, usize, usize, c_uint) -> CuResult,
  memcpy_dtoh: unsafe extern "C" fn(*mut c_void, u64, usize) -> CuResult,
  memset_d8: unsafe extern "C" fn(u64, u8, usize) -> CuResult
}

impl Api {
  // Each symbol takes the type of its field, as in `gpu::Cuda::load`.
  #[allow(clippy::missing_transmute_annotations)]
  fn load() -> Result<Self> {
    unsafe {
      // Already loaded by the capture path; this only takes a reference.
      let lib = libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
      if lib.is_null() {
        bail!("libcuda.so.1 not found");
      }
      macro_rules! sym {
        ($name:literal) => {{
          let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
          if p.is_null() {
            bail!(concat!("libcuda is missing ", $name));
          }
          std::mem::transmute(p)
        }};
      }
      Ok(Self {
        module_load_data_ex: sym!("cuModuleLoadDataEx"),
        module_get_function: sym!("cuModuleGetFunction"),
        module_unload: sym!("cuModuleUnload"),
        launch_kernel: sym!("cuLaunchKernel"),
        mem_alloc: sym!("cuMemAlloc_v2"),
        mem_alloc_pitch: sym!("cuMemAllocPitch_v2"),
        memcpy_dtoh: sym!("cuMemcpyDtoH_v2"),
        memset_d8: sym!("cuMemsetD8_v2")
      })
    }
  }
}

/// `diff_cells(cur, cur_pitch, prev, prev_pitch, width, height, cells, cols,
/// hashes, strips)`, launched with 16×16 blocks over the frame's 16 px
/// cells. Each thread takes one pixel: compares cur with prev (colour only:
/// the fourth byte is masked off), stores cur into prev, and adds
/// `detect::mix(pixel, x % 64)` to its row's hash; the block ORs its
/// threads' differences into the cell's byte (`bar.red.or.pred`), each row
/// of 16 threads sums its mixes with shuffles and adds them to the row hash
/// of its tile column (atomically: four blocks share one). Must match
/// `detect::cells` and `detect::row_hashes`, which the first frames are
/// checked against.
const PTX: &str = r#"
.version 6.0
.target sm_50
.address_size 64

.visible .entry diff_cells(
  .param .u64 p_cur,
  .param .u32 p_cur_pitch,
  .param .u64 p_prev,
  .param .u32 p_prev_pitch,
  .param .u32 p_width,
  .param .u32 p_height,
  .param .u64 p_cells,
  .param .u32 p_cols,
  .param .u64 p_hashes,
  .param .u32 p_strips
)
{
  .reg .pred %p<8>;
  .reg .b16 %h<2>;
  .reg .b32 %r<32>;
  .reg .b64 %rd<16>;

  ld.param.u64 %rd1, [p_cur];
  ld.param.u32 %r1, [p_cur_pitch];
  ld.param.u64 %rd2, [p_prev];
  ld.param.u32 %r2, [p_prev_pitch];
  ld.param.u32 %r3, [p_width];
  ld.param.u32 %r4, [p_height];
  ld.param.u64 %rd3, [p_cells];
  ld.param.u32 %r5, [p_cols];
  ld.param.u64 %rd4, [p_hashes];
  ld.param.u32 %r6, [p_strips];
  cvta.to.global.u64 %rd1, %rd1;
  cvta.to.global.u64 %rd2, %rd2;
  cvta.to.global.u64 %rd3, %rd3;
  cvta.to.global.u64 %rd4, %rd4;

  mov.u32 %r7, %tid.x;
  mov.u32 %r8, %tid.y;
  mov.u32 %r9, %ctaid.x;
  mov.u32 %r10, %ctaid.y;
  shl.b32 %r11, %r9, 4;
  add.u32 %r11, %r11, %r7;
  shl.b32 %r12, %r10, 4;
  add.u32 %r12, %r12, %r8;
  setp.lt.u32 %p1, %r11, %r3;
  setp.lt.u32 %p2, %r12, %r4;
  and.pred %p3, %p1, %p2;
  mov.u32 %r13, 0;
  mov.u32 %r14, 0;
  @!%p3 bra LOADED;
  mul.wide.u32 %rd5, %r12, %r1;
  add.u64 %rd5, %rd1, %rd5;
  mul.wide.u32 %rd6, %r11, 4;
  add.u64 %rd5, %rd5, %rd6;
  ld.global.u32 %r13, [%rd5];
  mul.wide.u32 %rd7, %r12, %r2;
  add.u64 %rd7, %rd2, %rd7;
  add.u64 %rd7, %rd7, %rd6;
  ld.global.u32 %r14, [%rd7];
  st.global.u32 [%rd7], %r13;
LOADED:
  and.b32 %r13, %r13, 16777215;
  and.b32 %r14, %r14, 16777215;
  setp.ne.u32 %p4, %r13, %r14;
  and.pred %p4, %p4, %p3;
  bar.red.or.pred %p5, 0, %p4;
  or.b32 %r15, %r7, %r8;
  setp.ne.u32 %p6, %r15, 0;
  @%p6 bra HASH;
  selp.u32 %r16, 1, 0, %p5;
  cvt.u16.u32 %h1, %r16;
  mad.lo.u32 %r17, %r10, %r5, %r9;
  cvt.u64.u32 %rd8, %r17;
  add.u64 %rd8, %rd3, %rd8;
  st.global.u8 [%rd8], %h1;
HASH:
  and.b32 %r18, %r11, 63;
  cvt.u64.u32 %rd9, %r13;
  cvt.u64.u32 %rd10, %r18;
  shl.b64 %rd10, %rd10, 32;
  or.b64 %rd9, %rd9, %rd10;
  add.s64 %rd9, %rd9, -7046029254386353131;
  shr.u64 %rd11, %rd9, 30;
  xor.b64 %rd9, %rd9, %rd11;
  mul.lo.s64 %rd9, %rd9, -4658895280553007687;
  shr.u64 %rd11, %rd9, 27;
  xor.b64 %rd9, %rd9, %rd11;
  mul.lo.s64 %rd9, %rd9, -7723592293110705685;
  shr.u64 %rd11, %rd9, 31;
  xor.b64 %rd9, %rd9, %rd11;
  selp.b64 %rd9, %rd9, 0, %p3;
  mov.b64 {%r19, %r20}, %rd9;
  shfl.sync.bfly.b32 %r21, %r19, 8, 31, 0xffffffff;
  shfl.sync.bfly.b32 %r22, %r20, 8, 31, 0xffffffff;
  mov.b64 %rd12, {%r21, %r22};
  add.u64 %rd9, %rd9, %rd12;
  mov.b64 {%r19, %r20}, %rd9;
  shfl.sync.bfly.b32 %r21, %r19, 4, 31, 0xffffffff;
  shfl.sync.bfly.b32 %r22, %r20, 4, 31, 0xffffffff;
  mov.b64 %rd12, {%r21, %r22};
  add.u64 %rd9, %rd9, %rd12;
  mov.b64 {%r19, %r20}, %rd9;
  shfl.sync.bfly.b32 %r21, %r19, 2, 31, 0xffffffff;
  shfl.sync.bfly.b32 %r22, %r20, 2, 31, 0xffffffff;
  mov.b64 %rd12, {%r21, %r22};
  add.u64 %rd9, %rd9, %rd12;
  mov.b64 {%r19, %r20}, %rd9;
  shfl.sync.bfly.b32 %r21, %r19, 1, 31, 0xffffffff;
  shfl.sync.bfly.b32 %r22, %r20, 1, 31, 0xffffffff;
  mov.b64 %rd12, {%r21, %r22};
  add.u64 %rd9, %rd9, %rd12;
  setp.ne.u32 %p7, %r7, 0;
  @%p7 bra DONE;
  @!%p2 bra DONE;
  shr.u32 %r23, %r11, 6;
  mad.lo.u32 %r24, %r12, %r6, %r23;
  mul.wide.u32 %rd13, %r24, 8;
  add.u64 %rd13, %rd4, %rd13;
  red.global.add.u64 [%rd13], %rd9;
DONE:
  ret;
}
"#;

/// Device buffers for one frame size.
struct Buffers {
  width: u32,
  height: u32,
  prev: u64,
  prev_pitch: usize,
  cells: u64,
  cells_len: usize,
  hashes: u64,
  hashes_len: usize
}

pub struct CudaDetector {
  cuda: Cuda,
  api: Api,
  ctx: CuCtx,
  module: CuModule,
  func: CuFunction,
  bufs: Option<Buffers>,
  /// `bufs.prev` holds the previous frame.
  have_ref: bool
}

// Used only from the encode thread.
unsafe impl Send for CudaDetector {}

/// The CUDA context and device pointer of an FFmpeg CUDA frame.
fn frame_ctx(frame: &ff::frame::Video) -> Result<(CuCtx, u64, usize, u32, u32)> {
  unsafe {
    let f = frame.as_ptr();
    let fref = (*f).hw_frames_ctx;
    if fref.is_null() {
      bail!("not a hardware frame");
    }
    let fc = (*fref).data as *mut ffi::AVHWFramesContext;
    if (*fc).format != ffi::AVPixelFormat::AV_PIX_FMT_CUDA {
      bail!("not a CUDA frame");
    }
    let hw = (*(*fc).device_ctx).hwctx as *mut ffi::AVCUDADeviceContext;
    let pitch = (*f).linesize[0];
    if pitch <= 0 || (*f).data[0].is_null() {
      bail!("CUDA frame without pixels");
    }
    Ok((
      (*hw).cuda_ctx as CuCtx,
      (*f).data[0] as u64,
      pitch as usize,
      (*f).width as u32,
      (*f).height as u32
    ))
  }
}

impl CudaDetector {
  /// Load the kernel into `frame`'s CUDA context.
  pub fn new(frame: &ff::frame::Video) -> Result<Self> {
    let cuda = Cuda::load()?;
    let api = Api::load()?;
    let (ctx, ..) = frame_ctx(frame)?;
    let mut module: CuModule = ptr::null_mut();
    let mut func: CuFunction = ptr::null_mut();
    let src = format!("{PTX}\0");
    let mut log = vec![0u8; 4096];
    unsafe {
      cuda.check((cuda.ctx_push)(ctx), "cuCtxPushCurrent")?;
      let r = (|| {
        let mut opts = [CU_JIT_ERROR_LOG_BUFFER, CU_JIT_ERROR_LOG_BUFFER_SIZE_BYTES];
        let mut vals = [
          log.as_mut_ptr().cast::<c_void>(),
          ptr::without_provenance_mut::<c_void>(log.len())
        ];
        let r = (api.module_load_data_ex)(
          &mut module,
          src.as_ptr().cast(),
          opts.len() as c_uint,
          opts.as_mut_ptr(),
          vals.as_mut_ptr()
        );
        if r != 0 {
          let msg = CStr::from_bytes_until_nul(&log)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
          return cuda
            .check(r, "cuModuleLoadDataEx")
            .with_context(|| format!("PTX: {msg}"));
        }
        cuda.check(
          (api.module_get_function)(&mut func, module, c"diff_cells".as_ptr()),
          "cuModuleGetFunction"
        )
      })();
      let mut popped = ptr::null_mut();
      (cuda.ctx_pop)(&mut popped);
      if let Err(e) = r {
        if !module.is_null() {
          (cuda.ctx_push)(ctx);
          (api.module_unload)(module);
          (cuda.ctx_pop)(&mut popped);
        }
        return Err(e);
      }
    }
    Ok(Self {
      cuda,
      api,
      ctx,
      module,
      func,
      bufs: None,
      have_ref: false
    })
  }

  /// Buffers for a `w`×`h` frame (context pushed).
  unsafe fn buffers(&mut self, w: u32, h: u32) -> Result<()> {
    if self
      .bufs
      .as_ref()
      .is_some_and(|b| b.width == w && b.height == h)
    {
      return Ok(());
    }
    unsafe { self.free_buffers() };
    self.have_ref = false;
    let c = &self.cuda;
    let cells_len = (w.div_ceil(MASK_CELL) * h.div_ceil(MASK_CELL)) as usize;
    let hashes_len = crate::scroll::strips(w) * h as usize;
    let mut b = Buffers {
      width: w,
      height: h,
      prev: 0,
      prev_pitch: 0,
      cells: 0,
      cells_len,
      hashes: 0,
      hashes_len
    };
    let r = unsafe {
      c.check(
        (self.api.mem_alloc_pitch)(
          &mut b.prev,
          &mut b.prev_pitch,
          w as usize * 4,
          h as usize,
          4
        ),
        "cuMemAllocPitch"
      )
      .and_then(|_| c.check((self.api.mem_alloc)(&mut b.cells, cells_len), "cuMemAlloc"))
      .and_then(|_| {
        c.check(
          (self.api.mem_alloc)(&mut b.hashes, hashes_len * 8),
          "cuMemAlloc"
        )
      })
    };
    // Kept even on failure, so whatever was allocated is freed.
    self.bufs = Some(b);
    r
  }

  /// Free the device buffers (context pushed).
  unsafe fn free_buffers(&mut self) {
    if let Some(b) = self.bufs.take() {
      for p in [b.prev, b.cells, b.hashes] {
        if p != 0 {
          unsafe { (self.cuda.mem_free)(p) };
        }
      }
    }
  }

  /// Compare and hash (context pushed).
  unsafe fn compare(
    &mut self, gpu: &ff::frame::Video, w: u32, h: u32, cells: &mut Vec<u8>, hashes: &mut Vec<u64>
  ) -> Result<bool> {
    let (_, cur, cur_pitch, fw, fh) = frame_ctx(gpu)?;
    if (fw, fh) != (w, h) {
      bail!("CUDA frame is {fw}x{fh}, expected {w}x{h}");
    }
    unsafe { self.buffers(w, h)? };
    let b = self.bufs.as_ref().unwrap();
    let c = &self.cuda;
    let (cols, rows) = (w.div_ceil(MASK_CELL), h.div_ceil(MASK_CELL));
    let mut cur = cur;
    let mut cur_pitch = cur_pitch as u32;
    let mut prev = b.prev;
    let mut prev_pitch = b.prev_pitch as u32;
    let (mut width, mut height) = (w, h);
    let mut cells_ptr = b.cells;
    let mut cols_arg = cols;
    let mut hashes_ptr = b.hashes;
    let mut strips = crate::scroll::strips(w) as u32;
    let mut args: [*mut c_void; 10] = [
      (&raw mut cur).cast(),
      (&raw mut cur_pitch).cast(),
      (&raw mut prev).cast(),
      (&raw mut prev_pitch).cast(),
      (&raw mut width).cast(),
      (&raw mut height).cast(),
      (&raw mut cells_ptr).cast(),
      (&raw mut cols_arg).cast(),
      (&raw mut hashes_ptr).cast(),
      (&raw mut strips).cast()
    ];
    let stream: CuStream = ptr::null_mut();
    unsafe {
      c.check(
        (self.api.memset_d8)(b.hashes, 0, b.hashes_len * 8),
        "cuMemsetD8"
      )?;
      c.check(
        (self.api.launch_kernel)(
          self.func,
          cols,
          rows,
          1,
          16,
          16,
          1,
          0,
          stream,
          args.as_mut_ptr(),
          ptr::null_mut()
        ),
        "cuLaunchKernel"
      )?;
      c.check((c.stream_synchronize)(stream), "diff_cells")?;
      cells.resize(b.cells_len, 0);
      hashes.resize(b.hashes_len, 0);
      c.check(
        (self.api.memcpy_dtoh)(cells.as_mut_ptr().cast(), b.cells, b.cells_len),
        "cuMemcpyDtoH"
      )?;
      c.check(
        (self.api.memcpy_dtoh)(hashes.as_mut_ptr().cast(), b.hashes, b.hashes_len * 8),
        "cuMemcpyDtoH"
      )?;
    }
    let compared = self.have_ref;
    self.have_ref = true;
    Ok(compared)
  }
}

impl Backend for CudaDetector {
  fn run(&mut self, frame: &Frame, cells: &mut Vec<u8>, hashes: &mut Vec<u64>) -> Result<bool> {
    let gpu = frame
      .gpu
      .as_ref()
      .ok_or_else(|| anyhow!("frame has no CUDA pixels"))?;
    let (ctx, ..) = frame_ctx(gpu)?;
    if ctx != self.ctx {
      bail!("the capture's CUDA context changed");
    }
    unsafe {
      self
        .cuda
        .check((self.cuda.ctx_push)(self.ctx), "cuCtxPushCurrent")?;
      let r = self.compare(gpu, frame.width, frame.height, cells, hashes);
      let mut popped = ptr::null_mut();
      (self.cuda.ctx_pop)(&mut popped);
      if r.is_err() {
        // The previous frame may be half overwritten.
        self.have_ref = false;
      }
      r
    }
  }

  fn reset(&mut self) {
    self.have_ref = false;
  }
}

impl Drop for CudaDetector {
  fn drop(&mut self) {
    unsafe {
      if (self.cuda.ctx_push)(self.ctx) != 0 {
        return;
      }
      self.free_buffers();
      (self.api.module_unload)(self.module);
      let mut popped = ptr::null_mut();
      (self.cuda.ctx_pop)(&mut popped);
    }
  }
}
