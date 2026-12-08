//! 64-byte cache-line-aligned storage and backing memory lifetimes for SHM readers.

/// 64-byte cache-line-aligned storage unit for Miri-clean / mmap-free SHM tests.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct Align64(pub [u8; 64]);

impl Default for Align64 {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

const _: () = {
    assert!(std::mem::size_of::<Align64>() == 64);
    assert!(std::mem::align_of::<Align64>() == 64);
};

pub(crate) enum ShmBacking {
    #[expect(dead_code, reason = "held only to keep the mapping alive")]
    Mmap(memmap2::Mmap),
    Boxed {
        ptr: *mut Align64,
        len: usize,
    },
    Borrowed,
}

// SAFETY: `Mmap` is Send+Sync and `Boxed` exclusively owns its heap allocation until `Drop`.
unsafe impl Send for ShmBacking {}
// SAFETY: Shared readers only perform atomic/immutable reads through the backing pointer.
unsafe impl Sync for ShmBacking {}

impl Drop for ShmBacking {
    fn drop(&mut self) {
        if let Self::Boxed { ptr, len } = *self {
            // SAFETY: `ptr` and `len` were created by `Box::into_raw` in `from_boxed`.
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
            }
        }
    }
}

impl ShmBacking {
    pub(crate) fn from_boxed(buf: Box<[Align64]>) -> (Self, *const u8) {
        let len = buf.len();
        let ptr = Box::into_raw(buf).cast::<Align64>();
        (Self::Boxed { ptr, len }, ptr.cast::<u8>().cast_const())
    }
}

pub(crate) fn read_aligned_magic(buf: &[Align64], offset: usize) -> [u8; 16] {
    let mut magic = [0u8; 16];
    for (i, dst) in magic.iter_mut().enumerate() {
        let pos = offset + i;
        *dst = buf[pos / 64].0[pos % 64];
    }
    magic
}
