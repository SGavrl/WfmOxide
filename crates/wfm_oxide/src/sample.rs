use rayon::prelude::*;
use std::mem::MaybeUninit;

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SampleType {
    U8,
    I8,
    U16Le,
    U16Be,
    I16Le,
    I16Be,
    I32Le,
    I32Be,
    F32Le,
}

impl SampleType {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            SampleType::U8 | SampleType::I8 => 1,
            SampleType::U16Le | SampleType::U16Be | SampleType::I16Le | SampleType::I16Be => 2,
            SampleType::I32Le | SampleType::I32Be | SampleType::F32Le => 4,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Affine {
    pub scale: f32,
    pub offset: f32,
}

impl Affine {
    #[inline(always)]
    pub fn apply(self, raw: f32) -> f32 {
        self.scale * raw + self.offset
    }
}

/// Below this sample count, dispatching to rayon costs more than the
/// per-element work saved — measured on a 100 k-sample LeCroy capture
/// where the serial path beat `lecroyparser`'s vectorised numpy multiply.
pub(crate) const SERIAL_THRESHOLD: usize = 256_000;

/// Samples handed to a worker at a time. Large enough to hide the cost of a
/// task, small enough to balance the load between cores.
const CHUNK: usize = 64 * 1024;

/// Build a vector of `n` elements by letting `fill(first_index, chunk)` write
/// every part of it, in parallel when there are enough elements.
///
/// The memory is handed out uninitialised: zeroing it first would write large
/// buffers twice, and the first time on a single thread.
///
/// # Safety
///
/// `fill` must initialise every element of the chunk it receives, or panic.
pub(crate) unsafe fn fill_chunks<T, F>(n: usize, fill: F) -> Vec<T>
where
    T: Copy + Send,
    F: Fn(usize, &mut [MaybeUninit<T>]) + Sync,
{
    let mut out = Vec::with_capacity(n);
    let spare = &mut out.spare_capacity_mut()[..n];
    if n < SERIAL_THRESHOLD {
        fill(0, spare);
    } else {
        spare
            .par_chunks_mut(CHUNK)
            .enumerate()
            .for_each(|(k, chunk)| fill(k * CHUNK, chunk));
    }
    // SAFETY: the chunks cover the first `n` elements and `fill` initialised them.
    unsafe { out.set_len(n) };
    out
}

/// Convert one `W`-byte sample every `stride` bytes of `src` into `dst`.
/// Initialises all of `dst`, or panics.
///
/// Iterating over slices instead of indexing keeps bounds checks out of the
/// loop, so LLVM can vectorise it.
#[inline(always)]
fn convert<const W: usize>(
    src: &[u8],
    stride: usize,
    dst: &mut [MaybeUninit<f32>],
    transform: Affine,
    read: impl Fn([u8; W]) -> f32,
) {
    #[inline(always)]
    fn run<const W: usize>(
        src: &[u8],
        stride: usize,
        dst: &mut [MaybeUninit<f32>],
        transform: Affine,
        read: impl Fn([u8; W]) -> f32,
    ) {
        // The last row may stop right after its sample, hence the remainder.
        let rows = src.chunks_exact(stride);
        let tail = rows.remainder();
        let full = src.len() / stride;
        let (body, last) = dst.split_at_mut(full);
        assert!(last.len() <= 1, "source shorter than the output");
        for (d, row) in body.iter_mut().zip(rows) {
            let mut b = [0u8; W];
            b.copy_from_slice(&row[..W]);
            d.write(transform.apply(read(b)));
        }
        if let [d] = last {
            let mut b = [0u8; W];
            b.copy_from_slice(&tail[..W]);
            d.write(transform.apply(read(b)));
        }
    }
    // Constant strides let LLVM pick SIMD shuffles for the common layouts:
    // one channel, or two or four interleaved ones.
    if stride == W {
        run(src, W, dst, transform, read)
    } else if stride == 2 * W {
        run(src, 2 * W, dst, transform, read)
    } else if stride == 4 * W {
        run(src, 4 * W, dst, transform, read)
    } else {
        run(src, stride, dst, transform, read)
    }
}

/// Decode `n` samples of type `ty` into volts. Sample `i` starts at byte
/// `first + i * stride` of `buf`.
///
/// Panics if a sample falls outside `buf`: callers validate the payload size.
pub fn decode_strided(
    buf: &[u8],
    first: usize,
    stride: usize,
    n: usize,
    ty: SampleType,
    transform: Affine,
) -> Vec<f32> {
    let width = ty.bytes_per_sample();
    if n == 0 {
        return Vec::new();
    }
    assert!(stride >= width, "stride shorter than a sample");
    let buf = &buf[first..first + (n - 1) * stride + width];
    let fill = |start: usize, dst: &mut [MaybeUninit<f32>]| {
        let from = start * stride;
        let src = &buf[from..from + (dst.len() - 1) * stride + width];
        match ty {
            SampleType::U8 => convert(src, stride, dst, transform, |b: [u8; 1]| b[0] as f32),
            SampleType::I8 => convert(src, stride, dst, transform, |b: [u8; 1]| b[0] as i8 as f32),
            SampleType::U16Le => convert(src, stride, dst, transform, |b| u16::from_le_bytes(b) as f32),
            SampleType::U16Be => convert(src, stride, dst, transform, |b| u16::from_be_bytes(b) as f32),
            SampleType::I16Le => convert(src, stride, dst, transform, |b| i16::from_le_bytes(b) as f32),
            SampleType::I16Be => convert(src, stride, dst, transform, |b| i16::from_be_bytes(b) as f32),
            SampleType::I32Le => convert(src, stride, dst, transform, |b| i32::from_le_bytes(b) as f32),
            SampleType::I32Be => convert(src, stride, dst, transform, |b| i32::from_be_bytes(b) as f32),
            SampleType::F32Le => convert(src, stride, dst, transform, f32::from_le_bytes),
        }
    };
    // SAFETY: `convert` initialises all of `dst`.
    unsafe { fill_chunks(n, fill) }
}

/// Decode `n` u8 samples starting at index `start` of a record whose even
/// samples are stored in `even` and odd ones in `odd`.
pub fn decode_interwoven(
    even: &[u8],
    odd: &[u8],
    start: usize,
    n: usize,
    transform: Affine,
) -> Vec<f32> {
    let volts = |b: u8| transform.apply(b as f32);
    let fill = |offset: usize, dst: &mut [MaybeUninit<f32>]| {
        let i = start + offset;
        // An odd first index leaves one sample outside the even/odd pairs.
        let (head, dst) = dst.split_at_mut((i % 2).min(dst.len()));
        if let [d] = head {
            d.write(volts(odd[i / 2]));
        }
        let first = i.div_ceil(2);
        let pairs = dst.len() / 2;
        // Both have exactly `pairs` elements, so the loop reaches every pair.
        let a = &even[first..first + pairs];
        let b = &odd[first..first + pairs];
        let (body, last) = dst.split_at_mut(2 * pairs);
        for ((d, &a), &b) in body.chunks_mut(2).zip(a).zip(b) {
            d[0].write(volts(a));
            d[1].write(volts(b));
        }
        if let [d] = last {
            d.write(volts(even[first + pairs]));
        }
    };
    // SAFETY: `head`, `body` and `last` cover all of `dst` and are all written.
    unsafe { fill_chunks(n, fill) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Affine = Affine { scale: 0.037, offset: -1.25 };
    const TYPES: [SampleType; 9] = [
        SampleType::U8,
        SampleType::I8,
        SampleType::U16Le,
        SampleType::U16Be,
        SampleType::I16Le,
        SampleType::I16Be,
        SampleType::I32Le,
        SampleType::I32Be,
        SampleType::F32Le,
    ];

    fn read(b: &[u8], ty: SampleType) -> f32 {
        match ty {
            SampleType::U8 => b[0] as f32,
            SampleType::I8 => b[0] as i8 as f32,
            SampleType::U16Le => u16::from_le_bytes([b[0], b[1]]) as f32,
            SampleType::U16Be => u16::from_be_bytes([b[0], b[1]]) as f32,
            SampleType::I16Le => i16::from_le_bytes([b[0], b[1]]) as f32,
            SampleType::I16Be => i16::from_be_bytes([b[0], b[1]]) as f32,
            SampleType::I32Le => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32,
            SampleType::I32Be => i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32,
            SampleType::F32Le => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        }
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 0x2545_f491u32;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    fn assert_same(got: &[f32], want: impl ExactSizeIterator<Item = f32>) {
        assert_eq!(got.len(), want.len());
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(g.to_bits() == w.to_bits() || (g.is_nan() && w.is_nan()), "sample {i}: {g} != {w}");
        }
    }

    #[test]
    fn strided_matches_sample_by_sample() {
        for n in [0, 1, 7, 1000, SERIAL_THRESHOLD + CHUNK / 2 + 3] {
            for ty in TYPES {
                let width = ty.bytes_per_sample();
                for stride in [width, 2 * width, 3 * width, 4 * width, 8 + 4 * width] {
                    // The last channel of a row: the record ends with its sample.
                    let first = 5 * stride + stride - width;
                    let buf = noise((5 + n) * stride);
                    let got = decode_strided(&buf, first, stride, n, ty, T);
                    assert_same(&got, (0..n).map(|i| T.apply(read(&buf[first + i * stride..], ty))));
                }
            }
        }
    }

    #[test]
    fn interwoven_matches_sample_by_sample() {
        let half = (SERIAL_THRESHOLD + CHUNK) / 2 + 10;
        let (even, odd) = (noise(half), noise(half + 1));
        for start in [0, 1, 2, 5] {
            for n in [0, 1, 2, 3, 1000, 1001, SERIAL_THRESHOLD + 1, 2 * half - start] {
                let got = decode_interwoven(&even, &odd, start, n, T);
                assert_same(&got, (start..start + n).map(|i| {
                    T.apply(if i % 2 == 0 { even[i / 2] } else { odd[i / 2] } as f32)
                }));
            }
        }
    }
}
