use super::*;

fn unb64(s: &str, alphabet: &[u8; 64]) -> Vec<u8> {
    let body = s.trim_end_matches('=');
    let mut out = Vec::new();
    let chars: Vec<u8> = body.bytes().collect();
    for chunk in chars.chunks(4) {
        let mut blk: u32 = 0;
        for &c in chunk {
            let idx = alphabet
                .iter()
                .position(|&a| a == c)
                .unwrap_or_else(|| panic!("not an alphabet digit: {}", c as char));
            blk = (blk << 6) | idx as u32;
        }
        blk <<= 6 * (4 - chunk.len() as u32);
        let shifts = [16u32, 8, 0];
        for &sh in shifts.iter().take(chunk.len() - 1) {
            out.push((blk >> sh) as u8);
        }
    }
    out
}

fn unmask_pair(c: &[u8]) -> (u8, u8) {
    (c[0] & 0x55 | c[1] & 0xAA, c[2] & 0x55 | c[3] & 0xAA)
}

/// 拆解 a_bogus，返回五十个字段、browser_info 与时间戳。
fn decode(sig: &str) -> ([u8; FIELD_COUNT], String, i64) {
    let p = unb64(sig, ALPHABET_S4);
    assert_eq!(unmask_pair(&p[..4]), (3, 82), "header magic");
    let plain = rc4(&[PAYLOAD_KEY], &p[4..]);
    let ver = &plain[..8];
    let frame = &plain[8..];
    let mut un = Vec::new();
    let (blocks, tail) = frame.as_chunks::<4>();
    for g in blocks {
        for i in 0..3 {
            un.push(g[i] & DATA_MASKS[i] | g[3] & NOISE_MASKS[i]);
        }
    }
    // 明文长度非 3 的倍数时，尾部 1~2 字节由 expandNoise 原样写出。
    un.extend_from_slice(tail);
    let mut fields = [0u8; FIELD_COUNT];
    for (i, &n) in FIELD_ORDER.iter().enumerate() {
        fields[n] = un[i];
    }
    let info_len = fields[79] as usize | (fields[80] as usize) << 8;
    let tail_len = fields[84] as usize | (fields[85] as usize) << 8;
    let end = FIELD_ORDER.len() + info_len + tail_len;
    // expandNoise 在明文长度 % 3 == 2 且末字节（校验和）为 0 时会丢弃该 0 字节；
    // 此时按字段声明的明文长度补回末尾 0（被丢弃的只可能是这个尾随 0）。
    let expected_len = end + 1;
    if un.len() + 1 == expected_len {
        un.push(0);
    }
    assert_eq!(un.len(), expected_len, "plain length");
    let mut sum = 0u8;
    for &b in ver {
        sum ^= b;
    }
    for &n in &FIELD_ORDER {
        sum ^= fields[n];
    }
    assert_eq!(un[end], sum, "checksum");
    let info =
        String::from_utf8(un[FIELD_ORDER.len()..FIELD_ORDER.len() + info_len].to_vec()).unwrap();
    let mut now = 0i64;
    for i in 0..6 {
        now |= (fields[29 + i] as i64) << (8 * i);
    }
    (fields, info, now)
}

#[test]
fn sm3_matches_gb_standard() {
    let d = sm3(b"abc");
    let got: String = d.iter().map(|b| format!("{:02x}", b)).collect();
    assert_eq!(
        got,
        "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
    );
}

#[test]
fn matches_browser_samples() {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/abogus_browser.json"
    ))
    .unwrap();
    let fx: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let samples = fx["samples"].as_array().unwrap();
    assert!(!samples.is_empty());

    for (i, s) in samples.iter().enumerate() {
        let sig = s["a_bogus"].as_str().unwrap();
        let query = s["query"].as_str().unwrap();
        let body = s["body"].as_str().unwrap();
        let ua = s["user_agent"].as_str().unwrap();
        let bi = s["browser_info"].as_str().unwrap();

        let (bf, info, now) = decode(sig);
        assert_eq!(info, bi, "sample {i} browser_info");
        let mut sg = Signer::with_browser_info(ua, bi);
        let mine = sg.fields(query, body, now);
        for &n in &FIELD_ORDER {
            if (60..=65).contains(&n) {
                continue; // 浏览器对这些 ink 字节做自由随机
            }
            assert_eq!(mine[n], bf[n], "sample {i} L{n}");
        }

        let ours_sig = sg.sign_at(query, body, now);
        let (ours, _, _) = decode(&ours_sig);
        for &n in &FIELD_ORDER {
            assert_eq!(ours[n], mine[n], "sample {i} signed L{n}");
        }
    }
}

#[test]
fn matches_go_reference_vectors() {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/abogus_go_vectors.json"
    ))
    .unwrap();
    let vecs: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
    assert!(vecs.len() >= 100);

    for (i, v) in vecs.iter().enumerate() {
        let sig = v["a_bogus"].as_str().unwrap();
        let query = v["query"].as_str().unwrap();
        let body = v["body"].as_str().unwrap();
        let ua = v["user_agent"].as_str().unwrap();
        let bi = v["browser_info"].as_str().unwrap();
        let now = v["now_ms"].as_i64().unwrap();

        let (gf, info, decoded_now) = decode(sig);
        assert_eq!(info, bi, "vector {i} browser_info");
        assert_eq!(decoded_now, now, "vector {i} timestamp");

        let mut sg = Signer::with_browser_info(ua, bi);
        let mine = sg.fields(query, body, now);
        for &n in &FIELD_ORDER {
            assert_eq!(mine[n], gf[n], "vector {i} L{n}");
        }

        let ours_sig = sg.sign_at(query, body, now);
        // 签名长度可因 expandNoise 丢弃末尾为 0 的校验和字节而相差 4 个 base64 字符，
        // 故不做长度相等断言，改为解码后逐字段比较确定性字段（Go 对拍）。
        let (ours, ours_info, ours_now) = decode(&ours_sig);
        assert_eq!(ours_info, bi);
        assert_eq!(ours_now, now);
        for &n in &FIELD_ORDER {
            assert_eq!(ours[n], gf[n], "vector {i} signed L{n}");
        }
    }
}

#[test]
fn sign_is_stable_across_repeated_calls() {
    let mut sg = Signer::with_browser_info(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/146.0.0.0",
        DEFAULT_BROWSER_INFO,
    );
    let now = 1_789_010_742_123i64;
    let a = sg.sign_at("aid=6383&device_platform=webapp", "", now);
    let b = sg.sign_at("aid=6383&device_platform=webapp", "", now);
    assert_ne!(a, b, "noise should vary between signatures");
    let (fa, info_a, now_a) = decode(&a);
    let (fb, info_b, now_b) = decode(&b);
    assert_eq!(info_a, info_b);
    assert_eq!(now_a, now_b);
    for &n in &FIELD_ORDER {
        assert_eq!(fa[n], fb[n], "deterministic field L{n}");
    }
}
