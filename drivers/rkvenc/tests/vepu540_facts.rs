//! Verification of the VEPU540 H.264 hardware encodings, scratch-buffer sizing formulas, and
//! intra-frame register defaults (`lemnos_driver_rkvenc::vepu541_h264::vepu540`).

#![cfg(target_os = "linux")]

use lemnos_driver_rkvenc::vepu541_h264::{RegisterSet, set, vepu540};

#[test]
fn encodings_fit_their_fields_and_klut_words_match_bit_for_bit() {
    let mut regs = RegisterSet::new();
    regs.set(set::reg017::SRC_CFMT, vepu540::SRC_CFMT_NV12)
        .unwrap();
    regs.set(set::reg013::ENC_STND, vepu540::ENC_STND_H264)
        .unwrap();
    vepu540::apply_intra_defaults(&mut regs, 1280, 800).unwrap();

    let job = regs.codec_job().unwrap();

    // Expected h264e_klut_weight[0..24] for I-slice (hal_h264e_vepu541.c:117-125).
    // Note: reg049 only has chrm_klut_wgt34_h9 (bits 0..9); bits 9..32 are reserved.
    const EXPECTED_KLUT: [u32; 24] = [
        0x0a00_0010,
        0x0006_4000,
        0x1400_0020,
        0x000c_8000,
        0x2800_0040,
        0x0019_4000,
        0x5080_0080,
        0x0032_c000,
        0xa100_0100,
        0x0065_8000,
        0x4280_0200,
        0x00cb_0001,
        0x8500_0400,
        0x0196_4002,
        0x0a00_0800,
        0x032c_8005,
        0x1400_1000,
        0x0659_400a,
        0x2880_2000,
        0x0cb2_c014,
        0x5100_4000,
        0x1965_c028,
        0xa280_8000,
        0x0000_0050,
    ];
    for (i, &want) in EXPECTED_KLUT.iter().enumerate() {
        assert_eq!(
            job.write[26 + i],
            want,
            "reg{:03} KLUT word mismatch",
            26 + i
        );
    }

    // Check VEPU540 reg016 (dspr_otsd=1 at bit 7, axi_brsp_cke=0 at bits 23:16).
    assert_eq!(job.write[16], 1 << 7);

    // Check L2 window is populated up through atr1_thd1_h264 (word 195 => len 196).
    let l2 = job.l2.expect("L2 window must be populated");
    assert_eq!(l2.registers.len(), 196);
    assert_eq!(l2.registers[12], 683 | (171 << 10)); // qnt_bias_comb
    assert_eq!(l2.registers[80], 0x0000_000e); // wgt_qp_grpa[0]
    assert_eq!(l2.registers[131], 0x001c_cccc); // wgt_qp_grpa[51]
    assert_eq!(l2.registers[132], 0x0000_000b); // wgt_qp_grpb[0]
    assert_eq!(l2.registers[183], 0x0016_dbcb); // wgt_qp_grpb[51]
    assert_eq!(l2.registers[195], 49); // atr1_thd1_h264
}

#[test]
fn pic_dimensions_and_scratch_sizes_match_mpp_formulas() {
    assert_eq!(vepu540::pic_fill(1280), 0);
    assert_eq!(vepu540::pic_d8_m1(1280), 159);
    assert_eq!(vepu540::pic_fill(1080), 8);
    assert_eq!(vepu540::pic_d8_m1(1080), 135);
    assert_eq!(vepu540::pic_fill(1), 15);
    assert_eq!(vepu540::pic_d8_m1(1), 1);

    // 1280x800: aligned_w = 1280, aligned_h = align_up(800, 64) + 16 = 832 + 16 = 848.
    assert_eq!(vepu540::rfpw_header_bytes(1280, 800), 24_576); // align_up(1280*848/64 = 16960, 8192)
    assert_eq!(vepu540::rfpw_body_bytes(1280, 800), 1_628_160); // 1280*848*3/2
    assert_eq!(vepu540::dspw_bytes(1280, 800), 73_728); // align_up(20*13*256 = 66560, 8192)

    // Verify all three scratch registers accept their carved offsets.
    assert_eq!(vepu540::INTRA_SCRATCH.len(), 3);
    let mut regs = RegisterSet::new();
    let mut off = 0u32;
    for spec in vepu540::INTRA_SCRATCH {
        off = off.next_multiple_of(spec.register.align);
        regs.set_stream_address(spec.register, 2, off).unwrap();
        off += (spec.bytes)(1280, 800);
    }

    // Verify bitstream register assignments and slice header flag.
    assert_eq!(vepu540::BITSTREAM_BASE, set::reg084::BSBB_ADDR);
    assert_eq!(vepu540::BITSTREAM_TOP, set::reg083::BSBT_ADDR);
    assert_eq!(vepu540::BITSTREAM_READ, set::reg085::BSBR_ADDR);
    assert_eq!(vepu540::BITSTREAM_START, set::reg086::ADR_BSBS);
    const { assert!(vepu540::WRITES_SLICE_HEADER) };
}

#[test]
fn me_and_wide_slice_split_work_across_resolutions() {
    for (w, h) in [(640, 480), (1280, 720), (1920, 1080), (2560, 1440)] {
        let mut regs = RegisterSet::new();
        vepu540::apply_intra_defaults(&mut regs, w, h).unwrap();
        let job = regs.codec_job().unwrap();
        let sli_crs_en = (job.write[23] >> set::reg023::SLI_CRS_EN.lsb) & 1;
        if w <= 1920 {
            assert_eq!(job.write[87], 0, "{w}x{h} should not force slice split");
            assert_eq!(sli_crs_en, 1, "{w}x{h} keeps sli_crs_en = 1");
        } else {
            assert_eq!(job.write[87] & 1, 1, "{w}x{h} must force slice split");
            assert_eq!(sli_crs_en, 0, "{w}x{h} clears sli_crs_en");
        }
    }
}
