use crate::types::{MediaError, PixelFormat, RawFrame};

pub(crate) fn checked_dimensions(width: u32, height: u32) -> Result<usize, MediaError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(MediaError::Encode(
            "NV12 dimensions must be non-zero and even".to_string(),
        ));
    }
    width
        .checked_mul(height)
        .map(|pixels| pixels as usize)
        .filter(|pixels| pixels.checked_add(pixels / 2).is_some())
        .ok_or_else(|| MediaError::Encode("frame dimensions overflow".to_string()))
}

/// Converts or copies a raw frame into tightly packed NV12 in `output`.
///
/// The output buffer is resized exactly; every byte is rewritten before success is returned.
pub fn frame_to_nv12(frame: &RawFrame, output: &mut Vec<u8>) -> Result<(), MediaError> {
    let pixels = checked_dimensions(frame.width, frame.height)?;
    output.resize(pixels + pixels / 2, 0);
    frame_to_nv12_slice(frame, output)
}

/// Converts or copies a raw frame into an exactly sized caller-provided NV12 buffer.
pub fn frame_to_nv12_slice(frame: &RawFrame, output: &mut [u8]) -> Result<(), MediaError> {
    let width = frame.width as usize;
    let pixels = checked_dimensions(frame.width, frame.height)?;
    let nv12_len = pixels + pixels / 2;
    if output.len() != nv12_len {
        return Err(MediaError::Encode(
            "NV12 output length does not match its dimensions".to_string(),
        ));
    }

    match frame.format {
        PixelFormat::Nv12 => {
            if frame.pixels.len() != nv12_len {
                return Err(MediaError::Encode(
                    "NV12 frame length does not match its dimensions".to_string(),
                ));
            }
            output.copy_from_slice(&frame.pixels);
            Ok(())
        }
        PixelFormat::I420 => copy_i420(frame, pixels, output),
        PixelFormat::Rgba32 | PixelFormat::Bgra32 => convert_rgba(frame, width, pixels, output),
    }
}

fn copy_i420(frame: &RawFrame, pixels: usize, output: &mut [u8]) -> Result<(), MediaError> {
    if frame.pixels.len() != pixels + pixels / 2 {
        return Err(MediaError::Encode(
            "I420 frame length does not match its dimensions".to_string(),
        ));
    }
    output[..pixels].copy_from_slice(&frame.pixels[..pixels]);
    let chroma_len = pixels / 4;
    let u_plane = pixels;
    let v_plane = pixels + chroma_len;
    for ((pair, u), v) in output[pixels..]
        .chunks_exact_mut(2)
        .zip(frame.pixels[u_plane..v_plane].iter())
        .zip(frame.pixels[v_plane..v_plane + chroma_len].iter())
    {
        pair[0] = *u;
        pair[1] = *v;
    }
    Ok(())
}

fn convert_rgba(
    frame: &RawFrame,
    width: usize,
    pixels: usize,
    output: &mut [u8],
) -> Result<(), MediaError> {
    if frame.pixels.len() != pixels * 4 {
        return Err(MediaError::Encode(
            "RGBA/BGRA frame length does not match its dimensions".to_string(),
        ));
    }
    let (luma, chroma) = output.split_at_mut(pixels);
    let mut planar = yuv::YuvBiPlanarImageMut {
        y_plane: yuv::BufferStoreMut::Borrowed(luma),
        y_stride: frame.width,
        uv_plane: yuv::BufferStoreMut::Borrowed(chroma),
        uv_stride: frame.width,
        width: frame.width,
        height: frame.height,
    };
    let stride = (width * 4) as u32;
    let result = match frame.format {
        PixelFormat::Rgba32 => yuv::rgba_to_yuv_nv12(
            &mut planar,
            &frame.pixels,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
        PixelFormat::Bgra32 => yuv::bgra_to_yuv_nv12(
            &mut planar,
            &frame.pixels,
            stride,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        ),
        _ => unreachable!(),
    };
    result.map_err(|error| {
        MediaError::Encode(format!("pixel input to NV12 conversion failed: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::frame_to_nv12;
    use crate::types::{PixelFormat, RawFrame};

    fn frame(format: PixelFormat, width: u32, height: u32, pixels: Vec<u8>) -> RawFrame {
        RawFrame::new(0, width, height, format, pixels)
    }

    #[test]
    fn converts_black_and_white_rgba() {
        let rgba = [
            0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        let mut output = Vec::new();
        frame_to_nv12(
            &frame(PixelFormat::Rgba32, 2, 2, rgba.to_vec()),
            &mut output,
        )
        .unwrap();
        assert_eq!(output, [16, 235, 16, 235, 128, 128]);
    }

    #[test]
    fn bgra_swizzles_channels() {
        // Red in BGRA byte order. Black/white cannot catch channel-order regressions.
        let bgra = [
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        let rgba = [
            255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        ];
        let mut output = Vec::new();
        let mut expected = Vec::new();
        frame_to_nv12(
            &frame(PixelFormat::Bgra32, 2, 2, bgra.to_vec()),
            &mut output,
        )
        .unwrap();
        frame_to_nv12(
            &frame(PixelFormat::Rgba32, 2, 2, rgba.to_vec()),
            &mut expected,
        )
        .unwrap();
        assert_eq!(output, expected);
    }

    #[test]
    fn copies_nv12_without_rewriting() {
        let nv12 = vec![1, 2, 3, 4, 5, 6];
        let mut output = Vec::new();
        frame_to_nv12(&frame(PixelFormat::Nv12, 2, 2, nv12.clone()), &mut output).unwrap();
        assert_eq!(output, nv12);
    }

    #[test]
    fn interleaves_i420_chroma() {
        let i420 = vec![10, 20, 30, 40, 101, 201];
        let mut output = Vec::new();
        frame_to_nv12(&frame(PixelFormat::I420, 2, 2, i420), &mut output).unwrap();
        assert_eq!(output, [10, 20, 30, 40, 101, 201]);
    }

    #[test]
    fn rejects_invalid_input() {
        let mut output = Vec::new();
        assert!(
            frame_to_nv12(&frame(PixelFormat::Rgba32, 3, 2, vec![0; 24]), &mut output).is_err()
        );
        assert!(
            frame_to_nv12(&frame(PixelFormat::Rgba32, 2, 2, vec![0; 15]), &mut output).is_err()
        );
        assert!(frame_to_nv12(&frame(PixelFormat::Nv12, 2, 2, vec![0; 5]), &mut output).is_err());
    }

    #[test]
    #[ignore = "performance benchmark; run with cargo test --release -- --ignored --nocapture"]
    fn bench_i420_to_nv12_4k() {
        use std::time::Instant;

        let width = 3840;
        let height = 2160;
        let pixels = width as usize * height as usize;
        let mut i420 = vec![0_u8; pixels + pixels / 2];
        for (index, byte) in i420.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let frame = frame(PixelFormat::I420, width, height, i420);
        let mut output = Vec::new();
        frame_to_nv12(&frame, &mut output).unwrap();
        let frames = 200;
        let start = Instant::now();
        for _ in 0..frames {
            frame_to_nv12(&frame, &mut output).unwrap();
            std::hint::black_box(&output);
        }
        println!("I420 4K -> NV12: {:?}/frame", start.elapsed() / frames);
    }
}
