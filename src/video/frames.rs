use rav1d::include::dav1d::headers::DAV1D_MC_UNKNOWN;

use super::{Result, decoder::Picture};

pub fn render_rgb24(picture: &Picture, rgb: &mut Vec<u8>) -> Result<()> {
    let (_, height) = picture.dimensions();
    render_top_rgb24(picture, height, rgb)
}

pub fn render_top_rgb24(picture: &Picture, max_rows: usize, rgb: &mut Vec<u8>) -> Result<()> {
    let (width, full_height) = picture.dimensions();
    let rows = max_rows.min(full_height);
    let [y, u, v] = picture.i420_planes()?;
    let header = picture.sequence_header()?;
    let matrix = if header.mtrx == DAV1D_MC_UNKNOWN {
        picture.matrix_hint.unwrap_or(DAV1D_MC_UNKNOWN)
    } else {
        header.mtrx
    };
    let (kr, kb) = match matrix {
        1 => (0.2126, 0.0722),
        2 | 5 | 6 => (0.299, 0.114),
        9 => (0.2627, 0.0593),
        value => return Err(format!("unsupported AV1 matrix coefficients {value}").into()),
    };
    let (y_offset, y_gain, chroma_gain) = if header.color_range == 0 {
        (16, 255.0 / 219.0, 255.0 / 224.0)
    } else {
        (0, 1.0, 1.0)
    };
    let kg = 1.0 - kr - kb;
    // The PyAV x86 reference uses a 13-bit matrix, floors each term separately
    // and shares each chroma sample across a 2×2 block when exporting at native size.
    const SCALE: i32 = 1 << 13;
    let fixed = |coefficient: f64| (coefficient * f64::from(SCALE)).round() as i32;
    let y_coeff = fixed(y_gain);
    let red_v = fixed(2.0 * (1.0 - kr) * chroma_gain);
    let blue_u = fixed(2.0 * (1.0 - kb) * chroma_gain);
    let green_u = fixed(-2.0 * (1.0 - kb) * kb / kg * chroma_gain);
    let green_v = fixed(-2.0 * (1.0 - kr) * kr / kg * chroma_gain);

    let rgb_stride = width * 3;
    rgb.resize(rgb_stride * rows, 0);
    let clamp = |value: i32| value.clamp(0, 255) as u8;
    for (row, output) in rgb.chunks_exact_mut(rgb_stride).enumerate() {
        let luma = &y.bytes[row * y.stride..][..width];
        let u_row = &u.bytes[row / 2 * u.stride..][..width.div_ceil(2)];
        let v_row = &v.bytes[row / 2 * v.stride..][..width.div_ceil(2)];
        for ((&cb, &cr), (y_pair, pixels)) in u_row
            .iter()
            .zip(v_row)
            .zip(luma.chunks(2).zip(output.chunks_mut(6)))
        {
            let cb = i32::from(cb) - 128;
            let cr = i32::from(cr) - 128;
            let r = (red_v * cr) >> 13;
            let g = ((green_u * cb) >> 13) + ((green_v * cr) >> 13);
            let b = (blue_u * cb) >> 13;
            for (&sample, pixel) in y_pair.iter().zip(pixels.as_chunks_mut::<3>().0) {
                let luma = ((i32::from(sample) - y_offset) * y_coeff) >> 13;
                *pixel = [clamp(luma + r), clamp(luma + g), clamp(luma + b)];
            }
        }
    }
    Ok(())
}

fn is_bt709_limited(picture: &Picture) -> Result<bool> {
    let header = picture.sequence_header()?;
    let matrix = if header.mtrx == DAV1D_MC_UNKNOWN {
        picture.matrix_hint.unwrap_or(DAV1D_MC_UNKNOWN)
    } else {
        header.mtrx
    };
    Ok(matrix == 1 && header.color_range == 0)
}

/// Write packed NV12 BT.709 limited-range video from `picture` (even dimensions required).
pub fn write_nv12(picture: &Picture, nv12: &mut Vec<u8>, rgb_scratch: &mut Vec<u8>) -> Result<()> {
    let (width, height) = picture.dimensions();
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err("NV12 requires even video dimensions".into());
    }
    nv12.resize(width * height * 3 / 2, 0);
    if is_bt709_limited(picture)? {
        let [y, u, v] = picture.i420_planes()?;
        let (y_dst, uv_dst) = nv12.split_at_mut(width * height);
        for (row, dst) in y_dst.chunks_exact_mut(width).enumerate() {
            dst.copy_from_slice(&y.bytes[row * y.stride..][..width]);
        }
        let cw = width / 2;
        for (row, dst) in uv_dst.chunks_exact_mut(width).enumerate() {
            let u_row = &u.bytes[row * u.stride..][..cw];
            let v_row = &v.bytes[row * v.stride..][..cw];
            for ((&cb, &cr), pair) in u_row.iter().zip(v_row).zip(dst.as_chunks_mut::<2>().0) {
                pair[0] = cb;
                pair[1] = cr;
            }
        }
        return Ok(());
    }
    render_rgb24(picture, rgb_scratch)?;
    rgb_to_nv12(rgb_scratch, nv12, width, height);
    Ok(())
}

/// Write packed I420 (YUV420p) BT.709 limited-range video from `picture` (even dimensions required).
pub fn write_i420(picture: &Picture, i420: &mut Vec<u8>, rgb_scratch: &mut Vec<u8>) -> Result<()> {
    let (width, height) = picture.dimensions();
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err("I420 requires even video dimensions".into());
    }
    i420.resize(width * height * 3 / 2, 0);
    if is_bt709_limited(picture)? {
        let [y, u, v] = picture.i420_planes()?;
        let y_len = width * height;
        let uv_len = y_len / 4;
        let (y_dst, uv_dst) = i420.split_at_mut(y_len);
        let (u_dst, v_dst) = uv_dst.split_at_mut(uv_len);
        for (row, dst) in y_dst.chunks_exact_mut(width).enumerate() {
            dst.copy_from_slice(&y.bytes[row * y.stride..][..width]);
        }
        let cw = width / 2;
        for (row, dst) in u_dst.chunks_exact_mut(cw).enumerate() {
            dst.copy_from_slice(&u.bytes[row * u.stride..][..cw]);
        }
        for (row, dst) in v_dst.chunks_exact_mut(cw).enumerate() {
            dst.copy_from_slice(&v.bytes[row * v.stride..][..cw]);
        }
        return Ok(());
    }
    render_rgb24(picture, rgb_scratch)?;
    rgb_to_i420(rgb_scratch, i420, width, height);
    Ok(())
}

pub fn rgb_to_nv12(rgb: &[u8], nv12: &mut [u8], width: usize, height: usize) {
    let pixels = width * height;
    let (y, uv) = nv12.split_at_mut(pixels);
    rgb_luma_bt709(rgb, y);
    for (pair, chroma) in rgb
        .chunks_exact(2 * width * 3)
        .zip(uv.chunks_exact_mut(width))
    {
        let (top, bottom) = pair.split_at(width * 3);
        for ((top, bottom), dest) in top
            .as_chunks::<6>()
            .0
            .iter()
            .zip(bottom.as_chunks::<6>().0)
            .zip(chroma.as_chunks_mut::<2>().0)
        {
            let (cb, cr) = chroma_bt709(top, bottom);
            dest[0] = cb;
            dest[1] = cr;
        }
    }
}

pub fn rgb_to_i420(rgb: &[u8], i420: &mut [u8], width: usize, height: usize) {
    let pixels = width * height;
    let cw = width / 2;
    let (y, uv) = i420.split_at_mut(pixels);
    let (u_plane, v_plane) = uv.split_at_mut(pixels / 4);
    rgb_luma_bt709(rgb, y);
    for ((pair, u_row), v_row) in rgb
        .chunks_exact(2 * width * 3)
        .zip(u_plane.chunks_exact_mut(cw))
        .zip(v_plane.chunks_exact_mut(cw))
    {
        let (top, bottom) = pair.split_at(width * 3);
        for (((top, bottom), u_dst), v_dst) in top
            .as_chunks::<6>()
            .0
            .iter()
            .zip(bottom.as_chunks::<6>().0)
            .zip(u_row.iter_mut())
            .zip(v_row.iter_mut())
        {
            let (cb, cr) = chroma_bt709(top, bottom);
            *u_dst = cb;
            *v_dst = cr;
        }
    }
}

fn rgb_luma_bt709(rgb: &[u8], y: &mut [u8]) {
    // Integer BT.709 limited-range coefficients scaled by 256.
    for (source, luma) in rgb.as_chunks::<3>().0.iter().zip(y) {
        let (r, g, b) = (
            i32::from(source[0]),
            i32::from(source[1]),
            i32::from(source[2]),
        );
        *luma = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(16, 235) as u8;
    }
}

fn chroma_bt709(top: &[u8], bottom: &[u8]) -> (u8, u8) {
    let sum = |i| {
        i32::from(top[i]) + i32::from(top[i + 3]) + i32::from(bottom[i]) + i32::from(bottom[i + 3])
    };
    let (r, g, b) = (sum(0), sum(1), sum(2));
    let cb = (128 + ((-26 * r - 87 * g + 112 * b + 512) >> 10)).clamp(16, 240) as u8;
    let cr = (128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)).clamp(16, 240) as u8;
    (cb, cr)
}
