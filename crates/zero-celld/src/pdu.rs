//! SMS PDU codec (3GPP TS 23.040 / 23.038).
//!
//! Supports SMS-SUBMIT encoding (GSM 7-bit or UCS2, with UDH concatenation
//! for long messages) and SMS-DELIVER decoding (incl. concatenated parts).
//! Pure functions, no I/O — unit tested below.

#[derive(Debug, Clone, PartialEq)]
pub enum PduError {
    BadHex,
    TooShort,
    Unsupported(&'static str),
    BadAddress,
}

type Result<T> = std::result::Result<T, PduError>;

// ---------- hex ----------

pub fn to_hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data {
        s.push_str(&format!("{:02X}", b));
    }
    s
}

pub fn from_hex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err(PduError::BadHex);
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        out.push(u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| PduError::BadHex)?);
    }
    Ok(out)
}

// ---------- semi-octet BCD addresses ----------

/// Encode digit string into semi-octet BCD bytes (first digit in low nibble,
/// 0xF padding when the digit count is odd).
pub fn encode_bcd(digits: &str) -> Vec<u8> {
    let ds: Vec<u8> = digits.bytes().filter(|b| b.is_ascii_digit()).map(|b| b - b'0').collect();
    let mut out = Vec::with_capacity((ds.len() + 1) / 2);
    for pair in ds.chunks(2) {
        let lo = pair[0];
        let hi = if pair.len() > 1 { pair[1] } else { 0x0F };
        out.push(lo | (hi << 4));
    }
    out
}

pub fn decode_bcd(data: &[u8], digit_count: usize) -> String {
    let mut s = String::with_capacity(digit_count);
    for &b in data {
        for nib in [b & 0x0F, b >> 4] {
            if s.len() >= digit_count {
                return s;
            }
            if nib <= 9 {
                s.push((b'0' + nib) as char);
            }
        }
    }
    s
}

/// Encode a phone number as (length_in_digits, TON/NPI, BCD bytes).
/// Numbers starting with '+' are international (0x91), others national (0x81).
fn encode_address(number: &str) -> Result<(u8, u8, Vec<u8>)> {
    let (ton, digits) = if let Some(rest) = number.strip_prefix('+') {
        (0x91u8, rest)
    } else {
        (0x81u8, number)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PduError::BadAddress);
    }
    Ok((digits.len() as u8, ton, encode_bcd(digits)))
}

// ---------- GSM 7-bit alphabet (TS 23.038) ----------

const ESC: u8 = 0x1B;

/// Basic alphabet indexed by septet value. ESC marks the escape septet.
const GSM7_BASIC: &[char] = &[
    '@', '£', '$', '¥', 'è', 'é', 'ù', 'ì', 'ò', 'Ç', '\n', 'Ø', 'ø', '\r', 'Å', 'å',
    'Δ', '_', 'Φ', 'Γ', 'Λ', 'Ω', 'Π', 'Ψ', 'Σ', 'Θ', 'Ξ', '\u{1B}', 'Æ', 'æ', 'ß', 'É',
    ' ', '!', '"', '#', '¤', '%', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/',
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', ':', ';', '<', '=', '>', '?',
    '¡', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O',
    'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Ä', 'Ö', 'Ñ', 'Ü', '§',
    '¿', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o',
    'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'ä', 'ö', 'ñ', 'ü', 'à',
];

fn gsm7_ext(c: char) -> Option<u8> {
    Some(match c {
        '\u{000C}' => 0x0A,
        '^' => 0x14,
        '{' => 0x28,
        '}' => 0x29,
        '\\' => 0x2F,
        '[' => 0x3C,
        '~' => 0x3D,
        ']' => 0x3E,
        '|' => 0x40,
        '€' => 0x65,
        _ => return None,
    })
}

fn gsm7_ext_char(v: u8) -> Option<char> {
    Some(match v {
        0x0A => '\u{000C}',
        0x14 => '^',
        0x28 => '{',
        0x29 => '}',
        0x2F => '\\',
        0x3C => '[',
        0x3D => '~',
        0x3E => ']',
        0x40 => '|',
        0x65 => '€',
        _ => return None,
    })
}

/// Convert text to GSM 7-bit septets (extension chars become ESC pairs).
/// Returns None when any character is not representable.
pub fn text_to_gsm7(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        if let Some(pos) = GSM7_BASIC.iter().position(|&b| b == c) {
            if pos == ESC as usize {
                return None; // literal ESC char is not encodable
            }
            out.push(pos as u8);
        } else if let Some(ext) = gsm7_ext(c) {
            out.push(ESC);
            out.push(ext);
        } else {
            return None;
        }
    }
    Some(out)
}

pub fn gsm7_to_text(septets: &[u8]) -> String {
    let mut s = String::with_capacity(septets.len());
    let mut i = 0;
    while i < septets.len() {
        let v = septets[i];
        if v == ESC {
            if i + 1 < septets.len() {
                if let Some(c) = gsm7_ext_char(septets[i + 1]) {
                    s.push(c);
                    i += 2;
                    continue;
                }
            }
            i += 1; // dangling escape: skip
            continue;
        }
        s.push(GSM7_BASIC[v as usize]);
        i += 1;
    }
    s
}

/// Pack septets into octets (LSB-first bit stream).
pub fn pack_septets(septets: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; (septets.len() * 7 + 7) / 8];
    for (i, &s) in septets.iter().enumerate() {
        let bit = i * 7;
        let byte = bit / 8;
        let shift = bit % 8;
        out[byte] |= s << shift;
        if shift > 1 && byte + 1 < out.len() {
            out[byte + 1] |= s >> (8 - shift);
        }
    }
    out
}

/// Unpack `count` septets starting at bit offset `skip_bits`.
pub fn unpack_septets(data: &[u8], skip_bits: usize, count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let bit = skip_bits + i * 7;
        let byte = bit / 8;
        if byte >= data.len() {
            break;
        }
        let shift = bit % 8;
        let mut v = data[byte] >> shift;
        if shift > 1 && byte + 1 < data.len() {
            v |= data[byte + 1] << (8 - shift);
        }
        out.push(v & 0x7F);
    }
    out
}

// ---------- UCS2 ----------

pub fn text_to_ucs2(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for u in text.encode_utf16() {
        out.extend_from_slice(&u.to_be_bytes());
    }
    out
}

pub fn ucs2_to_text(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn utf16_units(text: &str) -> usize {
    text.chars().map(|c| c.len_utf16()).sum()
}

/// Split text into chunks of at most `max_units` UTF-16 code units,
/// never splitting a surrogate pair.
fn split_ucs2(text: &str, max_units: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut cur_units = 0usize;
    for c in text.chars() {
        let u = c.len_utf16();
        if cur_units + u > max_units && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
            cur_units = 0;
        }
        cur.push(c);
        cur_units += u;
    }
    if !cur.is_empty() || parts.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Split septets into chunks of at most `max` septets, never splitting an
/// ESC pair across parts.
fn split_gsm7(septets: &[u8], max: usize) -> Vec<Vec<u8>> {
    let mut parts = Vec::new();
    let mut start = 0;
    while septets.len() - start > max {
        let mut end = start + max;
        if septets[end - 1] == ESC {
            end -= 1;
        }
        parts.push(septets[start..end].to_vec());
        start = end;
    }
    parts.push(septets[start..].to_vec());
    parts
}

// ---------- SMS-SUBMIT ----------

pub struct SubmitPart {
    /// Full PDU including the SCA octet (0x00 = use module default SMSC).
    pub pdu: Vec<u8>,
    /// Value for AT+CMGS=<len>: TPDU length in octets (PDU minus SCA).
    pub cmgs_len: usize,
}

const VP_ONE_DAY: u8 = 0xA7;

/// Encode an SMS-SUBMIT for `dest`/`text`. GSM 7-bit is used when the text
/// is fully representable, otherwise UCS2. Long texts are split with a
/// concatenation UDH carrying reference `concat_ref`.
pub fn encode_submit(dest: &str, text: &str, mr: u8, concat_ref: u8) -> Result<Vec<SubmitPart>> {
    let (da_len, da_ton, da_bcd) = encode_address(dest)?;
    if let Some(septets) = text_to_gsm7(text) {
        let chunks = if septets.len() <= 160 {
            vec![septets]
        } else {
            split_gsm7(&septets, 153)
        };
        let multi = chunks.len() > 1;
        let total = chunks.len() as u8;
        return Ok(chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| {
                let mut tpdu = vec![if multi { 0x51 } else { 0x11 }, mr, da_len, da_ton];
                tpdu.extend_from_slice(&da_bcd);
                tpdu.push(0x00); // PID
                tpdu.push(0x00); // DCS: GSM 7-bit
                tpdu.push(VP_ONE_DAY);
                let ud = if multi {
                    let udh = [0x05, 0x00, 0x03, concat_ref, total, (i + 1) as u8];
                    // UDH is 6 octets = 48 bits; with 1 fill bit the payload
                    // septets start at bit 49, i.e. 7 header septets in UDL.
                    let mut out = vec![0u8; (49 + chunk.len() * 7 + 7) / 8];
                    out[..6].copy_from_slice(&udh);
                    for (j, &s) in chunk.iter().enumerate() {
                        let bit = 49 + j * 7;
                        let byte = bit / 8;
                        let shift = bit % 8;
                        out[byte] |= s << shift;
                        if shift > 1 && byte + 1 < out.len() {
                            out[byte + 1] |= s >> (8 - shift);
                        }
                    }
                    tpdu.push((7 + chunk.len()) as u8); // UDL in septets incl. header
                    out
                } else {
                    tpdu.push(chunk.len() as u8);
                    pack_septets(&chunk)
                };
                tpdu.extend_from_slice(&ud);
                let cmgs_len = tpdu.len();
                let mut pdu = vec![0x00]; // SCA: use default SMSC
                pdu.extend_from_slice(&tpdu);
                SubmitPart { pdu, cmgs_len }
            })
            .collect());
    }
    // UCS2 path
    let chunks = if utf16_units(text) <= 70 {
        vec![text.to_string()]
    } else {
        split_ucs2(text, 67)
    };
    let multi = chunks.len() > 1;
    let total = chunks.len() as u8;
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            let mut tpdu = vec![if multi { 0x51 } else { 0x11 }, mr, da_len, da_ton];
            tpdu.extend_from_slice(&da_bcd);
            tpdu.push(0x00); // PID
            tpdu.push(0x08); // DCS: UCS2
            tpdu.push(VP_ONE_DAY);
            let body = text_to_ucs2(&chunk);
            let ud = if multi {
                let mut v = vec![0x05, 0x00, 0x03, concat_ref, total, (i + 1) as u8];
                v.extend_from_slice(&body);
                v
            } else {
                body
            };
            tpdu.push(ud.len() as u8); // UDL in octets for UCS2
            tpdu.extend_from_slice(&ud);
            let cmgs_len = tpdu.len();
            let mut pdu = vec![0x00];
            pdu.extend_from_slice(&tpdu);
            SubmitPart { pdu, cmgs_len }
        })
        .collect())
}

// ---------- SMS-DELIVER ----------

#[derive(Debug, Clone, PartialEq)]
pub struct ConcatInfo {
    pub ref_id: u16,
    pub total: u8,
    pub seq: u8,
}

#[derive(Debug, Clone)]
pub struct Deliver {
    pub sender: String,
    pub text: String,
    /// (year, month, day, hour, minute, second, tz offset in quarter hours, signed)
    pub timestamp: (u16, u8, u8, u8, u8, u8, i16),
    pub concat: Option<ConcatInfo>,
}

fn swap_bcd_byte(b: u8) -> u8 {
    ((b & 0x0F) << 4) | (b >> 4)
}

fn parse_scts(b: &[u8]) -> (u16, u8, u8, u8, u8, u8, i16) {
    let v = |x: u8| -> u8 {
        let s = swap_bcd_byte(x);
        (s >> 4) * 10 + (s & 0x0F)
    };
    let tz_raw = b[6];
    let tz_val = {
        let s = swap_bcd_byte(tz_raw & 0xF7);
        ((s >> 4) * 10 + (s & 0x0F)) as i16
    };
    let tz = if tz_raw & 0x08 != 0 { -tz_val } else { tz_val };
    (
        2000 + v(b[0]) as u16,
        v(b[1]),
        v(b[2]),
        v(b[3]),
        v(b[4]),
        v(b[5]),
        tz,
    )
}

pub fn decode_deliver(pdu: &[u8]) -> Result<Deliver> {
    let mut pos = 0usize;
    let need = |pos: usize, n: usize| -> Result<()> {
        if pos + n > pdu.len() {
            Err(PduError::TooShort)
        } else {
            Ok(())
        }
    };
    // SCA
    need(pos, 1)?;
    let sca_len = pdu[pos] as usize;
    pos += 1 + sca_len;
    // First octet
    need(pos, 1)?;
    let fo = pdu[pos];
    pos += 1;
    if fo & 0x03 != 0 {
        return Err(PduError::Unsupported("not an SMS-DELIVER"));
    }
    let udhi = fo & 0x40 != 0;
    // Originating address
    need(pos, 2)?;
    let oa_len = pdu[pos] as usize;
    let oa_ton = pdu[pos + 1];
    pos += 2;
    let oa_bytes = (oa_len + 1) / 2;
    need(pos, oa_bytes)?;
    let digits = decode_bcd(&pdu[pos..pos + oa_bytes], oa_len);
    pos += oa_bytes;
    let sender = if oa_ton & 0x70 == 0x10 {
        format!("+{}", digits)
    } else {
        digits
    };
    // PID + DCS
    need(pos, 2)?;
    let _pid = pdu[pos];
    let dcs = pdu[pos + 1];
    pos += 2;
    let is_ucs2 = (dcs & 0x0C) == 0x08 || dcs == 0x08;
    // SCTS
    need(pos, 7)?;
    let timestamp = parse_scts(&pdu[pos..pos + 7]);
    pos += 7;
    // UDL + UD
    need(pos, 1)?;
    let udl = pdu[pos] as usize;
    pos += 1;
    let ud = &pdu[pos..];
    // User data header
    let mut concat = None;
    let mut header_octets = 0usize;
    if udhi {
        if ud.is_empty() {
            return Err(PduError::TooShort);
        }
        let udhl = ud[0] as usize;
        header_octets = 1 + udhl;
        if ud.len() < header_octets {
            return Err(PduError::TooShort);
        }
        let mut hp = 1usize;
        while hp + 1 < header_octets {
            let iei = ud[hp];
            let iedl = ud[hp + 1] as usize;
            if hp + 2 + iedl > header_octets {
                break;
            }
            match (iei, iedl) {
                (0x00, 3) => {
                    concat = Some(ConcatInfo {
                        ref_id: ud[hp + 2] as u16,
                        total: ud[hp + 3],
                        seq: ud[hp + 4],
                    });
                }
                (0x08, 4) => {
                    concat = Some(ConcatInfo {
                        ref_id: u16::from_be_bytes([ud[hp + 2], ud[hp + 3]]),
                        total: ud[hp + 4],
                        seq: ud[hp + 5],
                    });
                }
                _ => {}
            }
            hp += 2 + iedl;
        }
    }
    let text = if is_ucs2 {
        let body = &ud[header_octets.min(ud.len())..];
        let body = &body[..(udl.saturating_sub(header_octets)).min(body.len())];
        ucs2_to_text(body)
    } else {
        let header_bits = header_octets * 8;
        let fill = (7 - (header_bits % 7)) % 7;
        let header_septets = (header_bits + fill) / 7;
        let count = udl.saturating_sub(header_septets);
        let septets = unpack_septets(ud, header_bits + fill, count);
        gsm7_to_text(&septets)
    };
    Ok(Deliver {
        sender,
        text,
        timestamp,
        concat,
    })
}

// ---------- CMGS length helper ----------

/// Parse a +CMGL-style PDU hex string into a Deliver.
pub fn decode_deliver_hex(hex: &str) -> Result<Deliver> {
    decode_deliver(&from_hex(hex)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gsm7_hellohello_packing() {
        let septets = text_to_gsm7("hellohello").unwrap();
        assert_eq!(to_hex(&pack_septets(&septets)), "E8329BFD4697D9EC37");
        let back = unpack_septets(&from_hex("E8329BFD4697D9EC37").unwrap(), 0, 10);
        assert_eq!(gsm7_to_text(&back), "hellohello");
    }

    #[test]
    fn submit_gsm7_known_vector() {
        // Hand-derived: dest +46708213456, "hellohello", MR 0, VP 1 day.
        let parts = encode_submit("+46708213456", "hellohello", 0, 0x42).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(
            to_hex(&parts[0].pdu),
            "0011000B916407283154F60000A70AE8329BFD4697D9EC37"
        );
        assert_eq!(parts[0].cmgs_len, 23);
    }

    #[test]
    fn submit_ucs2_chinese() {
        let parts = encode_submit("10010", "你好", 0, 0x42).unwrap();
        assert_eq!(parts.len(), 1);
        let hex = to_hex(&parts[0].pdu);
        // DCS 0x08 and UCS2 body 4F60 597D must be present.
        assert!(hex.contains("08A7044F60597D"), "hex={}", hex);
    }

    #[test]
    fn deliver_decode_constructed() {
        // Build a DELIVER: SCA 00, FO 04, OA +46708213456, PID 0, DCS 0,
        // SCTS 2023-01-15 12:13:59 +00, UDL 10, UD "hellohello".
        let mut pdu = vec![0x00, 0x04, 0x0B, 0x91];
        pdu.extend_from_slice(&encode_bcd("46708213456"));
        pdu.extend_from_slice(&[0x00, 0x00]);
        pdu.extend_from_slice(&[0x32, 0x10, 0x51, 0x21, 0x31, 0x95, 0x00]);
        pdu.push(0x0A);
        pdu.extend_from_slice(&from_hex("E8329BFD4697D9EC37").unwrap());
        let d = decode_deliver(&pdu).unwrap();
        assert_eq!(d.sender, "+46708213456");
        assert_eq!(d.text, "hellohello");
        assert_eq!(d.timestamp, (2023, 1, 15, 12, 13, 59, 0));
        assert!(d.concat.is_none());
    }

    #[test]
    fn long_ucs2_splits_and_reassembles() {
        let text: String = "长短信测试".repeat(30); // 150 chars, 150 UTF-16 units
        let parts = encode_submit("10010", &text, 0, 0x77).unwrap();
        assert_eq!(parts.len(), 3); // 67 + 67 + 16
        // Decode each part as if it were a DELIVER with the same UD:
        // instead verify UDH fields directly.
        for (i, p) in parts.iter().enumerate() {
            // SCA(1) FO(1) MR(1) DA(1+1+3) PID(1) DCS(1) VP(1) UDL(1) = 12 bytes, then UDH
            let udh = &p.pdu[12..18];
            assert_eq!(udh[0], 0x05);
            assert_eq!(udh[1], 0x00);
            assert_eq!(udh[2], 0x03);
            assert_eq!(udh[3], 0x77);
            assert_eq!(udh[4], 3);
            assert_eq!(udh[5], (i + 1) as u8);
        }
    }

    #[test]
    fn long_gsm7_splits() {
        let text = "a".repeat(200);
        let parts = encode_submit("+12345", &text, 0, 0x01).unwrap();
        assert_eq!(parts.len(), 2); // 153 + 47
    }

    #[test]
    fn deliver_concat_ucs2_roundtrip() {
        // Encode a long UCS2 submit, then translate part 1 into a DELIVER
        // frame and decode it back.
        let text: String = "你好世界".repeat(20); // 80 units -> 2 parts (67+13)
        let parts = encode_submit("10010", &text, 0, 0x99).unwrap();
        assert_eq!(parts.len(), 2);
        let sp = &parts[0].pdu;
        // submit layout: SCA1 FO1 MR1 DA(1+1+n) PID1 DCS1 VP1 UDL1 UD..
        // deliver layout: SCA1 FO1 OA(1+1+n) PID1 DCS1 SCTS7 UDL1 UD..
        let da_total = 2 + (sp[3] as usize + 1) / 2;
        let udl = sp[1 + 1 + 1 + da_total + 1 + 1 + 1] as usize;
        let ud = &sp[1 + 1 + 1 + da_total + 1 + 1 + 1 + 1..];
        let mut dpdu = vec![0x00, 0x44]; // FO: deliver + UDHI
        dpdu.extend_from_slice(&sp[3..3 + da_total]); // OA same encoding as DA
        dpdu.extend_from_slice(&[0x00, 0x08]); // PID, DCS UCS2
        dpdu.extend_from_slice(&[0x32, 0x10, 0x51, 0x21, 0x31, 0x95, 0x00]);
        dpdu.push(udl as u8);
        dpdu.extend_from_slice(ud);
        let d = decode_deliver(&dpdu).unwrap();
        let c = d.concat.unwrap();
        assert_eq!((c.ref_id, c.total, c.seq), (0x99, 2, 1));
        assert_eq!(d.text, "你好世界".repeat(16) + "你好世"); // first 67 units
    }
}
