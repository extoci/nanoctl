"""Build the submitted x86 code and benchmarks in isolation from UI dependencies."""
from pathlib import Path
import re
import subprocess

root = Path("compare")
src = root / "src"
src.mkdir(parents=True, exist_ok=True)
(root / "Cargo.toml").write_text("""[package]
name = "compare"
edition = "2024"
version = "0.1.0"
[dependencies]
anyhow = "=1.0.104"
yuv = "=0.8.21"
""")
agent = Path("crates/nanoctl-agent/src")
for name in ["bench_content", "pixel_format"]:
    (src / (name + ".rs")).write_text((agent / (name + ".rs")).read_text())

def read(ref, path):
    return subprocess.check_output(["git", "show", f"{ref}:{path}"], text=True)

def function(code, name):
    match = re.search(r"^( *)fn " + name + r"\(", code, re.M)
    end = code.index("\n" + match[1] + "}", match.end()) + len(match[1]) + 2
    return code[match.start():end] + "\n"

def tests(code, check, bench):
    return ("mod tests { use super::*; #[test]\n" + function(code, check)
            + "#[test] #[ignore]\n" + function(code, bench) + "}\n")

for pr, ref in [(692, "ac3cd875"), (693, "fad1138d")]:
    code = read(ref, agent / "udp_transport.rs" if pr == 692 else "apps/desktop/src/session.rs")
    data = "use std::time::Instant;\n"
    data += code[code.index("struct Gf256Tables"):code.index("\n}", code.index("fn cauchy_coef"))+2]
    data += "\n" + code[code.index("#[repr(align(16))]\nstruct Gf256NibbleTables"):code.rindex('#[cfg(target_arch = "aarch64")]', 0, code.index("unsafe fn gf256_xor_mul_neon"))]
    if pr == 692:
        for name in ["UDP_VIDEO_CHUNK", "VIDEO_FEC_HEADER_LEN", "VIDEO_FEC_MAX_SHARD_LEN", "VIDEO_FEC_PACKET_STRIDE"]:
            data += re.search("const " + name + ":[^;]+;", code)[0] + "\n"
        data += tests(code, "fec_avx512bw_matches_scalar_across_lengths_and_parity_counts", "benchmark_fec_avx512bw")
        dispatch = function(code, "accumulate_fec_parity_rows")
        data += dispatch
        for variant, disable in [("scalar", ["avx512bw","avx2","ssse3"]), ("avx2", ["avx512bw"]), ("ssse3", ["avx512bw", "avx2"])]:
            forced = dispatch.replace("accumulate_fec_parity_rows", variant)
            for feature in disable:
                forced = forced.replace(f'std::arch::is_x86_feature_detected!("{feature}")', "false")
            data += forced
        data += """
#[test]
fn dispatched_parity() {
    for count in 1..=16 {
        let mut expected = vec![0; count*VIDEO_FEC_PACKET_STRIDE];
        let mut actual = [expected.clone(),expected.clone(),expected.clone()];
        for index in 0..239 {
            let size = if index == 238 { 697 } else { 1160 };
            let bytes:Vec<_> = (0..size).map(|i| (i*17+index*7) as u8).collect();
            let coefs:Vec<_> = (0..count).map(|p| cauchy_coef(p,index,count)).collect();
            let len = (size as u16).to_le_bytes();
            scalar(&mut expected,count,&coefs,len,&bytes,gf256_nibble_tables());
            for (i,implementation) in [accumulate_fec_parity_rows,avx2,ssse3].iter().enumerate() {
                implementation(&mut actual[i],count,&coefs,len,&bytes,gf256_nibble_tables());
                assert!(expected==actual[i]);
            }
        }
    }
}
"""
    else:
        data += tests(code, "gf256_desktop_avx512bw_kernels_match_scalar", "benchmark_desktop_fec_avx512bw").replace("super::super::", "super::")
    data += """
#[test]
fn offsets() {
    if !std::arch::is_x86_feature_detected!("avx512bw") {return}
    for table in gf256_nibble_tables() {
        for len in [0,1,15,16,31,32,63,64,65,127,128,129,700,1160,1162] {
            let bytes:Vec<_>=(0..len+5).map(|n|(n*43+37) as u8).collect();
            let mut expected=vec![93;len+20];
            let mut actual=expected.clone();
            gf256_xor_mul_scalar(&mut expected[7..7+len],&bytes[5..],table);
            unsafe {gf256_xor_mul_avx512bw(&mut actual[7..7+len],&bytes[5..],table)}
            assert_eq!(expected,actual);
        }
    }
}
"""
    (src / f"pr{pr}.rs").write_text(data)

for pr, ref, suffix in [(694, "e6b29669", "avx512bw"), (698, "95d13010", "avx2_32b")]:
    code = read(ref, agent / "media_resize.rs")
    data = code[code.index("fn downscale_2x_vertical_row_scalar"):code.index("#[derive(Clone, Copy)]\nstruct HalfBandGeometry")]
    data += tests(code, f"downscale_2x_{suffix}_matches_scalar_bit_exact", f"benchmark_downscale_2x_{suffix}")
    data += code[code.index("#[derive(Clone, Copy)]\nstruct HalfBandGeometry"):code.index("impl BandJob<'_>")]
    dispatch = function(code, "downscale_2x_band")
    avx2 = dispatch.replace('std::arch::is_x86_feature_detected!("avx512bw")', "false")
    data += avx2.replace("downscale_2x_band","avx2_only")
    data += avx2.replace('std::arch::is_x86_feature_detected!("avx2")', "false").replace("downscale_2x_band","scalar")
    data += """
#[test]
fn moving_resize() {
    use crate::bench_content::{BenchScene,SceneKind};
    for kind in [SceneKind::Gaming, SceneKind::TextScroll] {
        for (w,h) in [(1920,1080),(2560,1440),(2562,1442),(3840,2160)] {
            let mut scene = BenchScene::new(kind,w,h,42);
            let mut expected = vec![0; w*h];
            let mut output = expected.clone();
            let mut scratch = Vec::new();
            let mut times = [Vec::new(), Vec::new()];
            let geom = HalfBandGeometry{src_width:w,src_height:h,target_width:w/2,target_height:h/2,band_y0:0,band_height:h/2};
            for i in 0..16 {
                let frame = scene.next_frame();
                scalar(frame,&mut expected,geom,&mut scratch);
                for j in 0..2 {
                    let k = (i+j)%2;
                    let start = std::time::Instant::now();
                    [avx2_only,downscale_2x_band][k](frame,&mut output,geom,&mut scratch);
                    times[k].push(start.elapsed().as_micros());
                    assert!(output==expected);
                }
            }
            for t in &mut times {t.sort();}
            println!("MOTION {kind:?} {w}x{h} AVX2 {} us auto {} us",times[0][8],times[1][8]);
        }
    }
}
"""
    (src / f"pr{pr}.rs").write_text(data)

for pr, ref, feature in [(695, "5f2acf8a", "avx512bw")]:
    code = read(ref, agent / "nv12.rs")
    data = "use crate::pixel_format::PixelFormat;\nuse anyhow::Result;\n"
    data += code[code.index("#[target_feature"):code.index("fn convert_nv12_band(")]
    data += function(code, "convert_nv12_band_yuv")
    data += function(code, "noise")
    data += "mod tests {use super::*; #[test] #[ignore]\n"
    data += function(code, "benchmark_nv12_" + ("avx2_maddubs" if pr == 696 else feature)) + "}\n"
    data += """
#[test]
fn scenes() {
    use crate::bench_content::{BenchScene,SceneKind};
    assert!(std::arch::is_x86_feature_detected!("FEATURE"));
    for kind in [SceneKind::Gaming,SceneKind::TextScroll] {
        let (w,h)=(1920usize,1080usize);
        let mut scene=BenchScene::new(kind,w,h,1);
        let pixels=w*h;
        let mut old=vec![0;pixels*3/2];
        let mut new=old.clone();
        let mut sum=[0.0;2];
        let mut changed=0usize;
        let mut peak=0;
        for _ in 0..60 {
            let frame=scene.next_frame();
            let (y,uv)=old.split_at_mut(pixels);
            convert_nv12_band_yuv(frame,y,uv,w,h,PixelFormat::Rgba).unwrap();
            let (y,uv)=new.split_at_mut(pixels);
            unsafe {convert_nv12_strided_FEATURE(frame,w*4,y,w,uv,w,w,h,PixelFormat::Rgba)};
            for ((a,b),rgb) in old.iter().zip(&new).zip(frame.chunks_exact(4)) {
                let reference=16.0+219.0*(0.299*rgb[0] as f64+0.587*rgb[1] as f64+0.114*rgb[2] as f64)/255.0;
                sum[0]+=(*a as f64-reference).powi(2);
                sum[1]+=(*b as f64-reference).powi(2);
                changed+=usize::from(a!=b);
            }
            peak=peak.max(old.iter().zip(&new).map(|(a,b)|a.abs_diff(*b)).max().unwrap());
        }
        println!("FEATURE {kind:?} changed luma {changed}, peak YUV {peak}, luma RMS {:?}",sum.map(|s|(s/(pixels*60) as f64).sqrt()));
    }
}
""".replace("FEATURE",feature)
    (src / f"pr{pr}.rs").write_text(data)
(src / "lib.rs").write_text("#![allow(unused)]\n" + "".join("mod " + p.stem + ";\n" for p in sorted(src.glob("*.rs")) if p.stem != "lib"))
