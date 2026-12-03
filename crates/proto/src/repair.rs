//! Repairing lost video datagrams (`feature::REPAIR`, docs/protocol.md "Loss repair"),
//! chosen by the round trip as WebRTC does: when it is short, the client asks for what is
//! missing ([`Nack`]) and the server sends it again from the last few hundred milliseconds it
//! keeps; when it is long, the server also sends a parity datagram after every `k` fragments
//! (the XOR of them), so one lost fragment in a group is rebuilt on arrival without waiting a
//! round trip. What parity can't rebuild is still asked for.
//!
//! The receiving side is [`crate::wire::Reassembler`] (`nacks`, parity in `push`); this is
//! the wire format and the arithmetic.

use crate::wire::{Error, Fragment, datagram};

/// A parity datagram has two bytes more than a fragment's header (the XOR of the group's
/// lengths): fragments of a frame with parity leave room for them, so every datagram fits.
pub const PARITY_EXTRA: usize = 2;

/// The largest group a fragment's flags can name (4 bits).
///
/// A parity datagram is always padded to `max`: QUIC puts datagrams that fit together into
/// one packet, and a short frame's only fragment and its parity sharing a packet would be
/// lost together (measured: 1% loss, 30 ms, typing: nothing rebuilt until padded).
pub const MAX_GROUP: u8 = 15;

/// Split one encoded frame into datagrams of at most `max` bytes each, with a parity
/// datagram after every `k` of them (and after the last, shorter group); `k` 0: none.
/// The fragments carry `k` in the high four bits of their flags.
pub fn fragments(mut head: Fragment, data: &[u8], max: usize, k: u8) -> Vec<Vec<u8>> {
    let k = k.min(MAX_GROUP);
    head.flags = (head.flags & 0x0F) | (k << 4);
    if k == 0 {
        return crate::wire::fragments(head, data, max);
    }
    let parts = crate::wire::fragments(head, data, max - PARITY_EXTRA);
    let mut out = Vec::with_capacity(parts.len() + parts.len().div_ceil(k as usize));
    for (g, group) in parts.chunks(k as usize).enumerate() {
        let mut p = Vec::new();
        let mut len = 0u16;
        for d in group {
            let payload = &d[Fragment::LEN..];
            len ^= payload.len() as u16;
            xor_into(&mut p, payload);
        }
        head.index = (g * k as usize) as u16;
        head.count = parts.len() as u16;
        let mut d = Vec::with_capacity(Fragment::LEN + PARITY_EXTRA + p.len());
        head.write(&mut d);
        d[0] = datagram::FEC;
        d.extend_from_slice(&len.to_le_bytes());
        d.extend_from_slice(&p);
        d.resize(max.max(d.len()), 0);
        out.extend(group.iter().cloned());
        out.push(d);
    }
    out
}

/// A parity datagram: the frame's header (index: the group's first fragment), the XOR of the
/// group's payload lengths, and the XOR of its payloads (each padded with zeros to the
/// longest).
pub fn read_parity(d: &[u8]) -> Result<(Fragment, u16, &[u8]), Error> {
    if d.first() != Some(&datagram::FEC) || d.len() < Fragment::LEN + PARITY_EXTRA {
        return Err(Error("not a parity datagram".into()));
    }
    let mut v = d[..Fragment::LEN].to_vec();
    v[0] = datagram::VIDEO;
    let (head, _) = Fragment::read(&v)?;
    if head.fec_k() == 0 || head.index % u16::from(head.fec_k()) != 0 {
        return Err(Error("bad parity group".into()));
    }
    let len = u16::from_le_bytes([d[Fragment::LEN], d[Fragment::LEN + 1]]);
    Ok((head, len, &d[Fragment::LEN + PARITY_EXTRA..]))
}

/// `acc ^= p`, `acc` grown with zeros to `p`'s length.
pub fn xor_into(acc: &mut Vec<u8>, p: &[u8]) {
    if acc.len() < p.len() {
        acc.resize(p.len(), 0);
    }
    for (a, b) in acc.iter_mut().zip(p) {
        *a ^= b;
    }
}

/// How long a frame missing pieces may stay silent, with later frames here, before it counts
/// as lost (the receiver's `wait_us`, [`crate::wire::Reassembler::poll`]): twice the round
/// trip and 60 ms; with repair, long enough for every try at asking again
/// (measured: at 30 ms and 5% loss the shorter wait gave up on a frame in ten that a second
/// try would have repaired, and a keyframe on a lossy link costs far more than the wait).
pub fn loss_wait_us(rtt_us: u64, repair: bool) -> u64 {
    let plain = rtt_us * 2 + 60_000;
    if !repair {
        return plain;
    }
    let retry = rtt_us + rtt_us / 2 + crate::wire::RETRY_SLACK_US;
    plain.max(retry * u64::from(crate::wire::MAX_TRIES) + rtt_us)
}

/// What the client lacks of one frame: those fragments, or (empty) all of it: a frame of
/// which nothing came, so its count isn't known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nack {
    pub stream: u16,
    pub frame: u32,
    pub indices: Vec<u16>,
}

/// Index lists longer than this are cut (the rest is asked for next time).
const MAX_INDICES: usize = 200;

/// Nacks as datagrams of at most `max` bytes: kind [`datagram::NACK`], then per frame u16
/// stream, u32 frame, u16 n, n × u16 index (n 0: the whole frame), to the end.
pub fn nack_datagrams(nacks: &[Nack], max: usize) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = vec![];
    for n in nacks {
        let idx = &n.indices[..n.indices.len().min(MAX_INDICES)];
        let need = 8 + 2 * idx.len();
        if out.last().is_none_or(|d| d.len() + need > max) {
            out.push(vec![datagram::NACK]);
        }
        let d = out.last_mut().unwrap();
        d.extend_from_slice(&n.stream.to_le_bytes());
        d.extend_from_slice(&n.frame.to_le_bytes());
        d.extend_from_slice(&(idx.len() as u16).to_le_bytes());
        for i in idx {
            d.extend_from_slice(&i.to_le_bytes());
        }
    }
    out
}

pub fn read_nacks(d: &[u8]) -> Result<Vec<Nack>, Error> {
    if d.first() != Some(&datagram::NACK) {
        return Err(Error("not a nack datagram".into()));
    }
    let mut r = &d[1..];
    let mut out = vec![];
    let short = || Error("nack datagram cut short".into());
    while !r.is_empty() {
        if r.len() < 8 {
            return Err(short());
        }
        let stream = u16::from_le_bytes([r[0], r[1]]);
        let frame = u32::from_le_bytes(r[2..6].try_into().unwrap());
        let n = u16::from_le_bytes([r[6], r[7]]) as usize;
        r = &r[8..];
        if r.len() < 2 * n {
            return Err(short());
        }
        let indices = r[..2 * n]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        r = &r[2 * n..];
        out.push(Nack {
            stream,
            frame,
            indices,
        });
    }
    Ok(out)
}

/// Repair as seen by a receiver (for stats and benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Fragments asked for (each once, however many times asked).
    pub asked: u64,
    /// Whole frames asked for.
    pub asked_whole: u64,
    /// Fragments that came after being asked for.
    pub resent: u64,
    /// Fragments rebuilt from parity.
    pub rebuilt: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nacks_round_trip() {
        let n = vec![
            Nack {
                stream: 0,
                frame: 7,
                indices: vec![1, 4],
            },
            Nack {
                stream: 1,
                frame: u32::MAX,
                indices: vec![],
            },
        ];
        let d = nack_datagrams(&n, 1200);
        assert_eq!(d.len(), 1);
        assert_eq!(read_nacks(&d[0]).unwrap(), n);
        assert!(read_nacks(&d[0][..d[0].len() - 1]).is_err());
        // Split across datagrams when they don't fit.
        let many: Vec<Nack> = (0..100)
            .map(|f| Nack {
                stream: 0,
                frame: f,
                indices: vec![1, 2, 3],
            })
            .collect();
        let d = nack_datagrams(&many, 300);
        assert!(d.iter().all(|d| d.len() <= 300));
        let back: Vec<Nack> = d.iter().flat_map(|d| read_nacks(d).unwrap()).collect();
        assert_eq!(back, many);
    }

    #[test]
    fn parity_fits_and_names_its_group() {
        let head = Fragment {
            frame: 3,
            ..Default::default()
        };
        let data: Vec<u8> = (0..10_000).map(|i| (i * 13) as u8).collect();
        let ds = fragments(head, &data, 1200, 4);
        assert!(ds.iter().all(|d| d.len() <= 1200));
        let parity: Vec<_> = ds.iter().filter(|d| d[0] == datagram::FEC).collect();
        assert!(parity.iter().all(|d| d.len() == 1200));
        let n = ds.len() - parity.len();
        assert_eq!(parity.len(), n.div_ceil(4));
        for (g, p) in parity.iter().enumerate() {
            let (h, _, _) = read_parity(p).unwrap();
            assert_eq!((h.index, h.count as usize, h.fec_k()), (g as u16 * 4, n, 4));
        }
    }
}
