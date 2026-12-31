//! Message and 802.11 framing between us, the chip and the controllers.

pub type Mac = [u8; 6];

pub const SUBTYPE_ASSOC_RESP: u8 = 0x10;
pub const SUBTYPE_RESERVED: u8 = 0x70;

const TXWI_LEN: usize = 20;
const RXWI_LEN: usize = 32;
const RXINFO_L2PAD: u32 = 1 << 14;

pub fn mac_string(m: &Mac) -> String {
    m.map(|b| format!("{b:02x}")).join(":")
}

/// Wrap a body for the chip: header, padding to four bytes, four zero bytes.
pub fn frame_message(info: u32, body: &[u8]) -> Vec<u8> {
    let len = body.len().next_multiple_of(4);
    let mut m = Vec::with_capacity(len + 8);
    m.extend((info | len as u32).to_le_bytes());
    m.extend(body);
    m.resize(4 + len + 4, 0);
    m
}

/// Transmit descriptor: OFDM, wait for an acknowledgement.
pub fn txwi(wcid: u8, len: usize) -> [u8; TXWI_LEN] {
    let mut t = [0; TXWI_LEN];
    t[0] = 0xa0;
    t[3] = 0x20;
    t[4] = 0x01;
    t[5] = wcid;
    t[6..8].copy_from_slice(&(len as u16).to_le_bytes());
    t
}

pub fn mgmt_header(subtype: u8, to: &Mac, us: &Mac) -> Vec<u8> {
    let mut h = vec![subtype, 0, 0, 0];
    h.extend(to);
    h.extend(us);
    h.extend(us);
    h.extend([0, 0]);
    h
}

pub fn qos_header(to: &Mac, us: &Mac, encrypted: bool) -> Vec<u8> {
    // QoS data, from access point; duration 144 us.
    let mut h = vec![0x88, if encrypted { 0x42 } else { 0x02 }, 144, 0];
    h.extend(to);
    h.extend(us);
    h.extend(us);
    h.extend([0, 0, 0, 0]);
    h
}

pub fn beacon(us: &Mac, channel: u8, pairing: bool) -> Vec<u8> {
    let mut frame = mgmt_header(0x80, &[0xff; 6], us);
    frame.extend([0; 8]); // timestamp, filled in by the chip
    frame.extend(100u16.to_le_bytes()); // interval
    frame.extend(0xc631u16.to_le_bytes()); // capabilities
    // Empty network name, then Microsoft's own element.
    frame.extend([0x00, 0x00, 0xdd, 0x10, 0x00, 0x50, 0xf2, 0x11, 0x01, 0x10]);
    frame.extend([pairing.into(), 0xa5, 0x30, 0x99, channel, 0, 0, 0, 0, 0]);
    // Descriptor: insert timestamp, OFDM, hardware sequence numbers, no acknowledgement.
    let mut out = vec![0; TXWI_LEN];
    out[0] = 0x08;
    out[3] = 0x20;
    out[4] = 0x02;
    out[6..8].copy_from_slice(&(frame.len() as u16).to_le_bytes());
    out.extend(frame);
    out
}

/// Something the dongle told us.
#[derive(Debug, PartialEq, Eq)]
pub enum Message<'a> {
    /// The button on the dongle was pressed.
    Button,
    /// The firmware lost contact with the controller in this slot. It does not say which
    /// controller that was, and the slot may have a new one by the time we read this.
    ClientLost(u8),
    /// The firmware crashed.
    Crash,
    Associate(Mac),
    Disassociate(Mac),
    PairRequest(Mac),
    EnableEncryption(Mac),
    Data {
        from: Mac,
        gip: &'a [u8],
    },
    /// Valid, but nothing we act on.
    Ignored(&'static str),
    Malformed(&'static str),
}

/// Decode one USB message. `us` is the dongle's own address.
pub fn parse<'a>(raw: &'a [u8], us: &Mac) -> Message<'a> {
    let Some((info, rest)) = raw.split_first_chunk::<4>() else {
        return Message::Malformed("short message");
    };
    let Some((body, _trailer)) = rest.split_last_chunk::<4>() else {
        return Message::Malformed("short message");
    };
    let info = u32::from_le_bytes(*info);
    if info >> 16 & 0xf == 1 {
        return Message::Ignored("command response");
    }
    match (info >> 27 & 7, info >> 20 & 0xf) {
        (0, _) | (1, 0x0c) => parse_wlan(body, us),
        (1, 0x04) => Message::Button,
        (1, 0x0d) => Message::Crash,
        (1, 0x0e) => match body.first() {
            Some(&w) => Message::ClientLost(w),
            None => Message::Malformed("empty client-lost event"),
        },
        (1, 0x0a) => Message::Ignored("channel event"),
        _ => Message::Ignored("unknown event"),
    }
}

fn header_len(fc: u16) -> usize {
    let order = if fc & 0x8000 != 0 { 4 } else { 0 };
    match fc & 0x0c {
        0x08 => {
            let four_addresses = if fc & 0x0300 == 0x0300 { 6 } else { 0 };
            24 + four_addresses + if fc & 0x80 != 0 { 2 + order } else { 0 }
        }
        0x04 if fc & 0xe0 == 0xc0 => 10,
        0x04 => 16,
        _ => 24 + order,
    }
}

fn parse_wlan<'a>(body: &'a [u8], us: &Mac) -> Message<'a> {
    if body.len() < RXWI_LEN + 2 {
        return Message::Malformed("short radio frame");
    }
    let (wi, frame) = body.split_at(RXWI_LEN);
    let word = |i: usize| u32::from_le_bytes([wi[i], wi[i + 1], wi[i + 2], wi[i + 3]]);
    // The slot number in here is only as good as the chip's table: go by the address instead.
    let (rxinfo, ctl) = (word(0), word(4));
    let mpdu = (ctl >> 16 & 0x3fff) as usize;
    let fc = u16::from_le_bytes([frame[0], frame[1]]);
    let hdr = header_len(fc);
    let pad = if rxinfo & RXINFO_L2PAD != 0 { 2 } else { 0 };
    // The chip hears its own beacons and reports a length it does not deliver.
    if mpdu + pad > frame.len() {
        return Message::Ignored("truncated frame");
    }
    if mpdu < hdr || hdr < 24 {
        return Message::Ignored("short or control frame");
    }
    let payload = &frame[hdr + pad..mpdu + pad];
    let (to, from) = (&frame[4..10], &frame[10..16]);
    // With the wide filter we also hear other networks. Their association requests must not
    // be taken for ours.
    if to != us {
        return Message::Ignored("frame for someone else");
    }
    let mut addr = [0; 6];
    addr.copy_from_slice(from);
    if addr[0] & 1 != 0 || addr == [0; 6] {
        return Message::Malformed("bad sender address");
    }
    match fc & 0xfc {
        0x88 => Message::Data {
            from: addr,
            gip: payload,
        },
        0x00 => Message::Associate(addr),
        0xa0 => Message::Disassociate(addr),
        0x70 => match payload {
            [0x70, 0x01, ..] => Message::PairRequest(addr),
            [0x70, 0x10, ..] => Message::EnableEncryption(addr),
            [0x70, _, ..] => Message::Ignored("unknown controller command"),
            _ => Message::Malformed("bad controller command"),
        },
        _ => Message::Ignored("other frame type"),
    }
}
