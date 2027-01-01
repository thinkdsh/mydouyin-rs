//! a_bogus 请求签名实现（从 MyDouyin `internal/sign` 移植，算法来自 bdms.js 1.0.1.19-fix.01）。

use super::sm3::sm3;
use std::time::{SystemTime, UNIX_EPOCH};

const SALT: &str = "dhzx";
const PAYLOAD_KEY: u8 = 0xD3;
const PAGE_ID: u32 = 6241;
const AID: u32 = 6383;
const FORTNIGHT_EPOCH: i64 = 1_721_836_800_000;

const ALPHABET_S3: &[u8; 64] = b"ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";
const ALPHABET_S4: &[u8; 64] = b"Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe";

pub const DEFAULT_BROWSER_INFO: &str = "1920|947|1920|1032|1920|1032|1920|1080|Win32";

const NOISE_MASKS: [u8; 3] = [0x91, 0x42, 0x2C];
const DATA_MASKS: [u8; 3] = [0x6E, 0xBD, 0xD3];

const FIELD_ORDER: [usize; 50] = [
    34, 44, 56, 61, 73, 29, 70, 45, 35, 49, 38, 66, 51, 68, 28, 48, 64, 47, 30, 71, 26, 55, 31, 69,
    59, 40, 62, 63, 27, 72, 41, 74, 57, 52, 42, 39, 33, 67, 53, 43, 65, 46, 36, 24, 60, 32, 79, 80,
    84, 85,
];

const FIELD_COUNT: usize = 86;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn int_n(&mut self, n: u32) -> u32 {
        (self.next_u64() % n as u64) as u32
    }
}

/// 以单个浏览器身份签发 `a_bogus` 的签名器。
pub struct Signer {
    user_agent: String,
    browser_info: String,
    rng: Rng,
}

impl Signer {
    pub fn new(user_agent: impl Into<String>) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        Self {
            user_agent: user_agent.into(),
            browser_info: DEFAULT_BROWSER_INFO.to_string(),
            rng: Rng::new(seed),
        }
    }

    pub fn with_browser_info(
        user_agent: impl Into<String>,
        browser_info: impl Into<String>,
    ) -> Self {
        let mut s = Self::new(user_agent);
        s.browser_info = browser_info.into();
        s
    }

    /// 用当前时间、系统随机源生成 `a_bogus`。
    pub fn sign(&mut self, query: &str, body: &str) -> String {
        self.sign_at(query, body, now_ms())
    }

    /// 指定毫秒时间戳签名（测试与对拍用）。
    pub fn sign_at(&mut self, query: &str, body: &str, now: i64) -> String {
        let fields = self.fields(query, body, now);

        let mut version = mask_pair(&mut self.rng, 1, 0, None, None);
        let low = probe_noise(&mut self.rng);
        let high = (self.rng.int_n(255) & 0x4D | 0xB2) as u8;
        version.extend(mask_pair(&mut self.rng, 1, 0, Some(low), Some(high)));

        let mut checksum = 0u8;
        for b in &version {
            checksum ^= b;
        }
        let mut plain = Vec::with_capacity(128);
        for &n in &FIELD_ORDER {
            checksum ^= fields[n];
            plain.push(fields[n]);
        }
        plain.extend(js_bytes(&self.browser_info));
        plain.extend(js_bytes(&format!("{},", (now + 3) & 0xFF)));
        plain.push(checksum);

        let high = self.rng.int_n(40) as u8;
        let header = mask_pair(&mut self.rng, 3, 82, None, Some(high));
        let frame = expand_noise(&mut self.rng, &plain);
        let mut sealed_input = version;
        sealed_input.extend(frame);
        let sealed = rc4(&[PAYLOAD_KEY], &sealed_input);

        let mut out = header;
        out.extend(sealed);
        b64(&out, ALPHABET_S4)
    }

    fn fields(&self, query: &str, body: &str, now: i64) -> [u8; FIELD_COUNT] {
        let qd = digest_twice(query);
        let bd = digest_twice(body);
        let ua_enc = b64(
            &rc4(&[0, 1, 14], &js_bytes(self.user_agent.trim())),
            ALPHABET_S3,
        );
        let ud = sm3(ua_enc.as_bytes());

        let mut f = [0u8; FIELD_COUNT];
        f[24] = 41;
        f[26] = ((now - FORTNIGHT_EPOCH) / (1000 * 60 * 60 * 24 * 14)) as u8;
        f[27] = 6;
        f[28] = 3;
        f[35] = 1;
        f[36] = 0;
        f[38] = 0x21;
        f[39] = 0;
        f[66] = 3;
        let info_len = js_bytes(&self.browser_info).len();
        f[79] = info_len as u8;
        f[80] = (info_len >> 8) as u8;
        let tail = js_bytes(&format!("{},", (now + 3) & 0xFF));
        f[84] = tail.len() as u8;
        f[85] = (tail.len() >> 8) as u8;

        put_le(&mut f, 29, now, 6);
        put_le(&mut f, 44, 14, 4);
        put_le(&mut f, 40, 0, 4);
        put_le(&mut f, 60, now - 1, 6);
        put_le(&mut f, 67, PAGE_ID as i64, 4);
        put_le(&mut f, 71, AID as i64, 4);

        chain(&mut f, &qd, [48, 49, 51], 9, 18, [3, 11, 12]);
        chain(&mut f, &bd, [52, 53, 55], 10, 19, [4, 8, 9]);
        chain(&mut f, &ud, [56, 57, 59], 11, 21, [5, 12, 13]);
        f
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn put_le(f: &mut [u8; FIELD_COUNT], first: usize, v: i64, n: usize) {
    for i in 0..n {
        f[first + i] = (v >> (8 * i)) as u8;
    }
}

fn chain(
    f: &mut [u8; FIELD_COUNT],
    d: &[u8; 32],
    slots: [usize; 3],
    i0: usize,
    i1: usize,
    canary: [usize; 3],
) {
    f[slots[0]] = d[i0];
    f[slots[1]] = d[i1];
    f[slots[2]] = canary_of(&d[canary[0]..], canary[1], canary[2]);
}

fn canary_of(d: &[u8], sentinel: usize, fallback: usize) -> u8 {
    for &b in d {
        if b as usize != sentinel {
            return b;
        }
    }
    fallback as u8
}

fn digest_twice(text: &str) -> [u8; 32] {
    let mut salted = text.as_bytes().to_vec();
    salted.extend_from_slice(SALT.as_bytes());
    let d = sm3(&salted);
    sm3(&d)
}

/// 按 SDK 方式把字符串转字节：U+0100 以下每 UTF-16 单元一字节，以上两字节大端。
fn js_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for u in s.encode_utf16() {
        if u & 0xFF00 != 0 {
            out.push((u >> 8) as u8);
        }
        out.push(u as u8);
    }
    out
}

fn probe_noise(rng: &mut Rng) -> u8 {
    let mut v = rng.int_n(240);
    if v > 109 {
        v += v % 2 + 1;
    }
    v as u8
}

fn mask_pair(rng: &mut Rng, a: u8, b: u8, low: Option<u8>, high: Option<u8>) -> Vec<u8> {
    let noise = rng.int_n(65535);
    let l = low.unwrap_or((noise & 0xFF) as u8);
    let h = high.unwrap_or(((noise >> 8) & 0xFF) as u8);
    vec![
        l & 0xAA | a & 0x55,
        l & 0x55 | a & 0xAA,
        h & 0xAA | b & 0x55,
        h & 0x55 | b & 0xAA,
    ]
}

fn expand_noise(rng: &mut Rng, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() / 3 * 4 + 4);
    let mut off = 0;
    while off < body.len() {
        let end = (off + 3).min(body.len());
        let chunk = &body[off..end];
        if chunk.len() < 3 {
            out.push(chunk[0]);
            if chunk.len() > 1 && chunk[1] != 0 {
                out.push(chunk[1]);
            }
        } else {
            let noise = rng.int_n(1000) as u8;
            for i in 0..3 {
                out.push(noise & NOISE_MASKS[i] | chunk[i] & DATA_MASKS[i]);
            }
            out.push(
                chunk[0] & NOISE_MASKS[0] | chunk[1] & NOISE_MASKS[1] | chunk[2] & NOISE_MASKS[2],
            );
        }
        off += 3;
    }
    out
}

/// SDK 变体 RC4：递减 S 盒种子与乘法密钥调度。
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut box_ = [0usize; 256];
    for i in 0..256 {
        box_[255 - i] = i;
    }
    let mut j = 0usize;
    for i in 0..256 {
        j = (j * box_[i] + j + key[i % key.len()] as usize) % 256;
        box_.swap(i, j);
    }
    let mut out = vec![0u8; data.len()];
    let mut i = 0usize;
    let mut j = 0usize;
    for (n, &c) in data.iter().enumerate() {
        i = (i + 1) % 256;
        j = (j + box_[i]) % 256;
        box_.swap(i, j);
        out[n] = c ^ box_[(box_[i] + box_[j]) % 256] as u8;
    }
    out
}

/// 自定义字母表 base64，源实现中的 `=` 补齐行为原样保留。
fn b64(data: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = Vec::with_capacity(data.len() / 3 * 4 + 4);
    let mut off = 0;
    while off < data.len() {
        let end = (off + 3).min(data.len());
        let chunk = &data[off..end];
        let mut blk = [0u8; 3];
        blk[..chunk.len()].copy_from_slice(chunk);
        let v = (blk[0] as u32) << 16 | (blk[1] as u32) << 8 | blk[2] as u32;
        for (i, sh) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(alphabet[((v >> sh) & 0x3F) as usize]);
            }
        }
        off += 3;
    }
    while out.len() % 4 != 0 {
        out.push(b'=');
    }
    String::from_utf8(out).expect("alphabet is ASCII")
}

#[cfg(test)]
mod tests;
