//! Maxwell sound-protocol types, response framing and frame parsing. Pure: no
//! device access, so it is tested without hardware on every platform.
use crate::model::SoundState;
pub(super) const ANC_MODES: [&str; 3] = ["On", "Transparency", "Off"];
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Query {
    Mix,
    Side,
    Level,
    Anc,
    Noise,
    Mute,
    Battery,
    EqIndex,
    EqBands,
    EqWriteAck,
    EqSelectAck,
    MaxSidetone,
    Shutdown,
    HeadsetFirmware,
    DongleFirmware,
}
/// An incomplete frame holds at most 191 bytes; the next report adds at most 61.
/// Even at the six-byte minimum frame size, 64 slots cover that bounded input.
/// Keeps duplicate fields in wire order for protocol diagnostics without allocating.
#[derive(Debug)]
pub struct QueryUpdates {
    fields: [Query; 64],
    len: usize,
}
impl Default for QueryUpdates {
    fn default() -> Self {
        Self {
            fields: [Query::Mix; 64],
            len: 0,
        }
    }
}
impl QueryUpdates {
    pub(super) fn push(&mut self, query: Query) {
        self.fields[self.len] = query;
        self.len += 1;
    }
    pub fn contains(&self, query: &Query) -> bool {
        self.fields[..self.len].contains(query)
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
impl IntoIterator for QueryUpdates {
    type Item = Query;
    type IntoIter = std::iter::Take<std::array::IntoIter<Query, 64>>;
    fn into_iter(self) -> Self::IntoIter {
        self.fields.into_iter().take(self.len)
    }
}
fn replace_text(target: &mut Option<String>, value: &str) {
    if target.as_deref() != Some(value) {
        if let Some(text) = target {
            text.clear();
            text.push_str(value);
        } else {
            *target = Some(value.into());
        }
    }
}
pub const QUERIES: [Query; 7] = [
    Query::Mix,
    Query::Side,
    Query::Level,
    Query::Anc,
    Query::Noise,
    Query::Mute,
    Query::Battery,
];
pub(super) fn consume_report_bytes_with_slot(
    stream: &mut Vec<u8>,
    bytes: &[u8],
    state: &mut SoundState,
    mut observed: impl FnMut(&[u8], Option<Query>, &SoundState),
    eq_slot: Option<u8>,
) -> QueryUpdates {
    if bytes.len() < 3 || bytes[1] as usize > bytes.len() - 3 {
        return QueryUpdates::default();
    }
    let route = if state.transport == Some(crate::model::Connection::WiredUsb) {
        0
    } else {
        0x80
    };
    if bytes[0] != 7 || bytes[1] > 61 || bytes[2] != route {
        return QueryUpdates::default();
    }
    stream.extend_from_slice(&bytes[3..3 + bytes[1] as usize]);
    let mut updated = QueryUpdates::default();
    while stream.len() >= 4 {
        if stream[0] != 5 || !matches!(stream[1], 0x5b | 0x5d) {
            stream.remove(0);
            continue;
        }
        let len = u16::from_le_bytes([stream[2], stream[3]]) as usize + 4;
        if !(6..=192).contains(&len) {
            stream.remove(0);
            continue;
        }
        if stream.len() < len {
            break;
        }
        let q = if let Some(snapshot) =
            eq_slot.and_then(|slot| crate::eq::parse_bands(slot, &stream[..len]))
        {
            state.eq_bands = Some(snapshot);
            Some(Query::EqBands)
        } else {
            parse_frame(&stream[..len], state)
        };
        observed(&stream[..len], q, state);
        if let Some(q) = q {
            updated.push(q);
        }
        stream.drain(..len);
    }
    if stream.len() > 256 {
        stream.clear();
    }
    updated
}
pub(super) fn continuation_allowed(report: &[u8], stream: &[u8], already_extra: usize) -> bool {
    // Only finish a response that has actually started. An empty mailbox must
    // never cause a tight read loop. The caller allows at most two extra reads.
    already_extra < 2
        && report.len() >= 3
        && report[1] != 0
        && stream.first() == Some(&5)
        && (stream.len() < 2 || matches!(stream[1], 0x5b | 0x5d))
        && (stream.len() < 4 || {
            let expected = u16::from_le_bytes([stream[2], stream[3]]) as usize + 4;
            (6..=192).contains(&expected) && stream.len() < expected
        })
}
pub(super) fn firmware(frame: &[u8]) -> Option<[u16; 4]> {
    let [5, 0x5d, len, 0, 7, 0x1c, 0, 0, n, text @ ..] = frame else {
        return None;
    };
    if text.len() != *n as usize || *len as usize != text.len() + 5 {
        return None;
    }
    crate::model::version_parts(std::str::from_utf8(text).ok()?)
}
pub fn parse_frame(b: &[u8], s: &mut SoundState) -> Option<Query> {
    if b.len() < 7
        || b[0] != 5
        || !matches!(b[1], 0x5b | 0x5d)
        || u16::from_le_bytes([b[2], b[3]]) as usize + 4 != b.len()
    {
        return None;
    }
    if (b[4], b[5]) == (0x30, 0x2e) && s.capabilities.is_some_and(|caps| !caps.anc) {
        return None;
    }
    let anc = s.capabilities.is_some_and(|caps| caps.anc);
    let q = match (b[4], b[5]) {
        (7, 0x1c) if anc => {
            s.headset_fw = Some(firmware(b)?);
            Query::HeadsetFirmware
        }
        (0x83, 0x2c)
            if anc
                && b.len() == 17
                && b[1] == 0x5b
                && b[6..9] == [0, 1, 0]
                && b[9..13] == b[13..17] =>
        {
            let seconds = u16::from_le_bytes([b[11], b[12]]);
            if b[9] != u8::from(seconds != 0) || b[10] != 0 {
                return None;
            }
            s.shutdown = Some(crate::model::Shutdown::from_seconds(seconds)?);
            Query::Shutdown
        }
        (0, 9)
            if b.len() == 9
                && b[6..] == [0, 0, 0]
                && s.capabilities.is_some_and(|caps| !caps.anc) =>
        {
            Query::EqSelectAck
        }
        (0x83, 0x2c) if b.len() == 10 && b[6] == 0 && b[8] == 0 => match b[7] {
            0x0b if b[9] <= 20 => {
                let chat = b[9] * 5;
                s.mix = Some((100 - chat, chat));
                Query::Mix
            }
            7 if b[9] <= 1 => {
                s.sidetone = Some(b[9] != 0);
                Query::Side
            }
            _ => return None,
        },
        (1, 9) if b.len() == 10 && b[7] == 0 && b[8] == 0 => match b[6] {
            0 if (1..=10).contains(&b[9]) && s.capabilities.is_some_and(|caps| !caps.anc) => {
                s.eq_index = Some(b[9] - 1);
                Query::EqIndex
            }
            0x2d if b[9] > 0 => {
                s.sidetone_max = Some(b[9]);
                Query::MaxSidetone
            }
            0x2c if s.sidetone_max.is_some_and(|max| b[9] <= max) => {
                s.sidetone_level = s
                    .sidetone_max
                    .map(|max| (b[9] as f32 * 100. / max as f32).round() as u8);
                Query::Level
            }
            0x24 if b[9] <= 2 => {
                replace_text(&mut s.noise, ["Off", "Low", "High"][b[9] as usize]);
                Query::Noise
            }
            0x22 if matches!(b[9], 0 | 255) => {
                s.muted = Some(b[9] == 0);
                Query::Mute
            }
            _ => return None,
        },
        (0x30, 0x2e) if b.len() == 9 && b[6] == 0x0c && b[7] == 0 && b[8] == 0 => {
            Query::EqSelectAck
        }
        (0x30, 0x2e) if b.len() == 9 && b[6] == 0x0b && b[7] == 0 && b[8] == 0 => Query::EqWriteAck,
        (0x30, 0x2e) if b.len() == 9 && b[6] == 0x0d && b[7] == 0 && b[8] < 10 => {
            s.eq_index = Some(b[8]);
            Query::EqIndex
        }
        (0x30, 0x2e) if b.len() == 9 && b[6] == 2 && b[7] == 0 && b[8] <= 2 => {
            replace_text(&mut s.anc, ANC_MODES[b[8] as usize]);
            Query::Anc
        }
        (0xd6, 0x0c) if b.len() == 9 && b[6] == 0 && b[7] == 0 && b[8] <= 100 => {
            s.battery = Some(b[8]);
            Query::Battery
        }
        _ => return None,
    };
    Some(q)
}

#[cfg(test)]
fn consume_report_bytes(
    stream: &mut Vec<u8>,
    bytes: &[u8],
    state: &mut SoundState,
    observed: impl FnMut(&[u8], Option<Query>, &SoundState),
) -> QueryUpdates {
    consume_report_bytes_with_slot(stream, bytes, state, observed, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wired_frames_reject_wireless_routing_and_use_the_reported_sidetone_range() {
        let mut state = SoundState {
            transport: Some(crate::model::Connection::WiredUsb),
            ..Default::default()
        };
        let mut stream = vec![];
        let mut report = vec![7, 10, 0x80, 5, 0x5b, 6, 0, 1, 9, 0x2d, 0, 0, 40];
        assert!(consume_report_bytes(&mut stream, &report, &mut state, |_, _, _| {}).is_empty());
        report[2] = 0;
        assert!(
            consume_report_bytes(&mut stream, &report, &mut state, |_, _, _| {})
                .contains(&Query::MaxSidetone)
        );
        assert_eq!(
            parse_frame(&[5, 0x5b, 6, 0, 1, 9, 0x2c, 0, 0, 20], &mut state),
            Some(Query::Level)
        );
        assert_eq!(state.sidetone_level, Some(50));
        assert_eq!(
            parse_frame(&[5, 0x5b, 6, 0, 1, 9, 0x2c, 0, 0, 41], &mut state),
            None
        );
    }
    #[test]
    fn legacy_eq_selection_is_one_based_and_never_parsed_as_anc() {
        let mut state = SoundState {
            capabilities: Some(crate::model::Capabilities {
                anc: false,
                eq_edit: false,
            }),
            ..Default::default()
        };
        for raw in 1..=10 {
            assert_eq!(
                parse_frame(&[5, 0x5b, 6, 0, 1, 9, 0, 0, 0, raw], &mut state),
                Some(Query::EqIndex)
            );
            assert_eq!(state.eq_index, Some(raw - 1));
        }
        assert_eq!(
            parse_frame(&[5, 0x5b, 5, 0, 0, 9, 0, 0, 0], &mut state),
            Some(Query::EqSelectAck)
        );
        state.capabilities.as_mut().unwrap().anc = true;
        assert_eq!(
            parse_frame(&[5, 0x5b, 6, 0, 1, 9, 0, 0, 0, 7], &mut state),
            None
        );
    }
    #[test]
    fn eq_read_frames_use_q_before_gain_and_survive_fragmentation() {
        let mut expected = crate::eq::sample(8);
        expected.bands[3].q = 1.41;
        expected.bands[3].gain = -4.;
        let mut wire = vec![5, 0x5b, 143, 0, 0x30, 0x2e, 0x32];
        for band in expected.bands {
            wire.extend_from_slice(&[band.id, band.kind]);
            wire.extend_from_slice(&band.frequency.to_le_bytes());
            wire.extend_from_slice(&band.q.to_le_bytes());
            wire.extend_from_slice(&band.gain.to_le_bytes());
        }
        for chunk_size in 1..=61 {
            let mut stream = vec![];
            let mut state = SoundState::default();
            for payload in wire.chunks(chunk_size) {
                let mut report = vec![7, payload.len() as u8, 0x80];
                report.extend_from_slice(payload);
                consume_report_bytes_with_slot(
                    &mut stream,
                    &report,
                    &mut state,
                    |_, _, _| {},
                    Some(8),
                );
            }
            assert_eq!(state.eq_bands, Some(expected));
            assert!(stream.is_empty());
        }
        let mut unsolicited = SoundState::default();
        let mut stream = vec![];
        for payload in wire.chunks(59) {
            let mut report = vec![7, payload.len() as u8, 0x80];
            report.extend_from_slice(payload);
            consume_report_bytes(&mut stream, &report, &mut unsolicited, |_, _, _| {});
        }
        assert_eq!(unsolicited.eq_bands, None);
        wire[21] = 0; // Duplicate band ID.
        assert!(crate::eq::parse_bands(8, &wire).is_none());
    }
    #[test]
    fn fragments_preserve_each_mix_value_at_every_split_boundary() {
        let frames = [
            5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, 9, 5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, 10,
        ];
        for split in 1..frames.len() {
            let mut stream = vec![];
            let mut state = SoundState::default();
            let mut observed = vec![];
            let mut updates = vec![];
            for piece in [&frames[..split], &frames[split..]] {
                let mut report = vec![7, piece.len() as u8, 0x80];
                report.extend_from_slice(piece);
                updates.extend(consume_report_bytes(
                    &mut stream,
                    &report,
                    &mut state,
                    |_, q, s| {
                        if q == Some(Query::Mix) {
                            observed.push(s.mix.unwrap().1);
                        }
                    },
                ));
            }
            assert_eq!(observed, vec![45, 50], "split at {split}");
            assert_eq!(updates, vec![Query::Mix, Query::Mix], "split at {split}");
            assert_eq!(state.mix, Some((50, 50)));
            assert!(stream.is_empty());
        }
    }
    #[test]
    fn packed_reports_keep_all_updates_across_report_boundaries() {
        let mut wire = vec![];
        for value in 0..=20 {
            wire.extend_from_slice(&[5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, value]);
        }
        let mut stream = vec![];
        let mut state = SoundState::default();
        let mut values = vec![];
        let mut updates = vec![];
        for payload in wire.chunks(61) {
            let mut report = vec![7, payload.len() as u8, 0x80];
            report.extend_from_slice(payload);
            updates.extend(consume_report_bytes(
                &mut stream,
                &report,
                &mut state,
                |_, field, state| {
                    if field == Some(Query::Mix) {
                        values.push(state.mix.unwrap().1);
                    }
                },
            ));
        }
        assert_eq!(updates, vec![Query::Mix; 21]);
        assert_eq!(values, (0..=20).map(|v| v * 5).collect::<Vec<_>>());
        assert_eq!(state.mix, Some((0, 100)));
        assert!(stream.is_empty());
    }
    #[test]
    fn continuation_reads_require_partial_data_and_have_a_fixed_budget() {
        let partial = [5, 0x5b, 6];
        let nonempty = [7, 3, 0x80, 5, 0x5b, 6];
        assert!(continuation_allowed(&nonempty, &partial, 0));
        assert!(continuation_allowed(&nonempty, &partial, 1));
        assert!(!continuation_allowed(&nonempty, &partial, 2));
        assert!(!continuation_allowed(&[7, 0, 0x80], &partial, 0));
        assert!(!continuation_allowed(&nonempty, &[], 0));
        assert!(!continuation_allowed(&nonempty, &[0, 0, 0], 0));
        assert!(!continuation_allowed(
            &nonempty,
            &[5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, 9],
            0
        ));
    }
    #[test]
    fn anc_wire_modes_match_headset() {
        for (raw, name) in [(0, "On"), (1, "Transparency"), (2, "Off")] {
            let mut state = SoundState::default();
            assert_eq!(
                parse_frame(&[5, 0x5b, 5, 0, 0x30, 0x2e, 2, 0, raw], &mut state),
                Some(Query::Anc)
            );
            assert_eq!(state.anc.as_deref(), Some(name));
            assert_eq!(
                ANC_MODES.iter().position(|s| *s == name),
                Some(raw as usize)
            );
        }
    }
    #[test]
    fn validates_frames_and_bounds() {
        let mut s = SoundState::default();
        assert_eq!(
            parse_frame(&[5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, 12], &mut s),
            Some(Query::Mix)
        );
        assert_eq!(s.mix, Some((40, 60)));
        assert_eq!(
            parse_frame(&[5, 0x5b, 6, 0, 0x83, 0x2c, 0, 11, 0, 255], &mut s),
            None
        );
        assert_eq!(s.mix, Some((40, 60)));
        assert_eq!(parse_frame(&[5, 0x5b, 6, 0, 0x83], &mut s), None);
    }
}
