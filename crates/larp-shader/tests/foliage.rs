//! Regression check for the RDNA foliage path against a local pipeline catalog.
use larp_shader::emit;

#[test]
#[ignore = "requires LARP_KILLS_GO_ON=all and LARP_FOLIAGE_TEST_FILE pointing at a recorded shader catalog"]
fn recorded_pixel_discards_keep_derivatives() {
    let data = std::fs::read(std::env::var_os("LARP_FOLIAGE_TEST_FILE").unwrap()).unwrap();
    assert_eq!(&data[..8], b"VICPSHD1");
    emit::set_host_amd(true);
    emit::set_host_max_wave(64);
    assert!(emit::no_live_quads());
    assert!(emit::kills_go_on());
    assert!(larp_shader::SWITCHES.contains(&"LARP_KILLS_GO_ON"));
    let mut tail = &data[8..];
    let (mut examined, mut programs, mut kept) = (0, 0, 0);
    while tail.len() >= 4 && programs < 48 {
        let n = u32::from_le_bytes(tail[..4].try_into().unwrap()) as usize;
        let container = &tail[4..4 + n];
        tail = &tail[4 + n..];
        examined += 1;
        if emit::live_quad_kills(container) == 0 {
            continue;
        }
        let output = emit::translate(container).unwrap();
        assert!(output.dxil.starts_with(b"DXBC"));
        assert!(emit::live_quads_fell_back().is_none());
        let [quad_reads, continued] = emit::live_quads_lowered();
        assert_eq!(quad_reads, 0);
        kept += continued;
        programs += 1;
    }
    eprintln!("catalog entries {examined}, pixel programs {programs}, continued discards {kept}");
    assert_eq!(programs, 48);
    assert!(kept > 0);
}
