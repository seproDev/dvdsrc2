use std::{
    fmt,
    io::{Seek, SeekFrom},
};

use crate::{
    audio_frame_reader::{demux_audio, AudioFrameReader},
    bindings::a52,
    dvdio::{cache_seek_reader::CacheSeekReader, proper_dvd_reader::ProperDvdReader},
    index::IndexedVts,
    vobu_range::{EVobu, VobuRange},
};

#[derive(Debug)]
pub struct XAudioFrameVobuInfo {
    pub sector_start: u32,
    pub demuxed_absolute_offset: u32,

    pub real_real_demuxed_size: u32,
    pub real_demuxed_size: u32,
    pub demuxed_size: u32,

    pub cut_front: usize,
    pub cut_back: usize,
}

pub struct AudioFramesInfo {
    pub reader: CacheSeekReader<AudioFrameReader>,
    pub ac3_fingerprint: (i32, i32, i32),
    pub frame_cnt: u32,
    pub frame_length: u32,

    //cutoff
    //pos values mean cutoff
    //neg mean add padding
    pub pts_cutoff_start: i64,

    pub pts_cut_end: u32,

    pub samples_per_frame: u32,

    pub lpcm_quant: u32,
    pub lpcm_sample_rate: u32,
    pub lpcm_channels: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFramePlacement {
    pub source_frame: u32,
    pub output_start_sample: i64,
    pub copy_start_sample: i64,
    pub copy_end_sample: i64,
    pub has_preroll: bool,
}

pub struct TimedAudioFramesInfo {
    pub frames: AudioFramesInfo,
    pub placements: Vec<AudioFramePlacement>,
    pub num_samples: i64,
}

#[derive(Debug)]
pub struct AudioDemuxError(&'static str);

impl fmt::Display for AudioDemuxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for AudioDemuxError {}

pub fn raw_audio_frames_init(
    mut reader: CacheSeekReader<ProperDvdReader>,
    vobus: Vec<EVobu>,
    audio: u8,
    is_lpcm: bool,
) -> AudioFramesInfo {
    let is_ac3 = !is_lpcm;
    let codec_packet_length = if is_ac3 { 2880 } else { 150 };

    let real_stream_idx = audio as u8 + if is_ac3 { 0x80 } else { 0xA0 };
    let selection_start_ptm = vobus[0].v.first_ptm;

    let has_requested_audio = |vobu: &EVobu| {
        vobu.v
            .streams
            .iter()
            .any(|stream| stream.id == real_stream_idx)
    };
    let first_audio_vobu_idx = vobus
        .iter()
        .position(&has_requested_audio)
        .expect("Didn't find requested audio in any selected VOBU");
    let last_audio_vobu_idx = vobus
        .iter()
        .rposition(has_requested_audio)
        .expect("Didn't find requested audio in any selected VOBU");

    if first_audio_vobu_idx != 0 {
        eprintln!(
            "Didn't find requested audio in first VOBU ({}), using VOBU {}",
            vobus.len(),
            first_audio_vobu_idx
        );
    }
    let first_audio_stream = vobus[first_audio_vobu_idx]
        .v
        .streams
        .iter()
        .find(|stream| stream.id == real_stream_idx)
        .unwrap();

    let mut stream_buffer = Vec::with_capacity(first_audio_stream.packets.total_bytes as _);

    reader
        .seek(SeekFrom::Start(
            vobus[first_audio_vobu_idx].v.sector_start as u64 * 2048,
        ))
        .unwrap();
    demux_audio(
        &mut reader,
        first_audio_stream.packets.total_bytes as _,
        &mut stream_buffer,
        real_stream_idx as _,
        false,
    )
    .unwrap();

    let mut packet_lenght = 13333338;

    //  let mut cutable_sample_length = 28282;

    let mut ac3_fingerprint = (0, 0, 0);

    let mut samples_per_frame = 6 * 256;

    let mut lpcm_quant = 0;
    let mut lpcm_samplerate = 0;
    let mut lpcm_channels = 0;

    if is_ac3 {
        let ss = determine_packet_length_ac3(
            &mut stream_buffer[first_audio_stream.packets.know_units[0].offset as usize..],
        );
        packet_lenght = ss.0;
        //   cutable_sample_length  = ss.0;
        ac3_fingerprint = ss.1;
    } else if is_lpcm {
        let ib = stream_buffer[1];
        lpcm_quant = match (ib & 0b11000000) >> 6 {
            0 => 16,
            1 => 20,
            2 => 24,
            _ => unreachable!(),
        };
        assert!(lpcm_quant == 16 || lpcm_quant == 24);
        lpcm_samplerate = match (ib & 0b00110000) >> 4 {
            0 => 48_000,
            1 => 96_000,
            _ => unreachable!(),
        } as u64;
        lpcm_channels = ((ib & 0b11) + 1) as u64;
        //Frame size in bytes = (sample rate)*(quantization)*(number of channels)/4800.
        samples_per_frame = lpcm_samplerate / 600;

        let frame_size = samples_per_frame * lpcm_quant * lpcm_channels;
        assert_eq!(frame_size % 8, 0);
        let frame_size = frame_size / 8;

        packet_lenght = frame_size as usize;
        //dbg!(packet_lenght);
        //cutable_sample_length = (quant * channels)  as usize / 8;
    }

    //let mut start_unit = 0;
    let mut start_byte_offset = 0;
    let mut start_offset_pts = 0;

    'outer: for (_, a) in first_audio_stream.packets.know_units.iter().enumerate() {
        //dbg!(a.pts, vobus[0].first_ptm);
        for j in 0..a.frame_cnt as u32 {
            let frame_length = codec_packet_length;
            let frame_start = a.pts + frame_length * (j);
            let frame_end = a.pts + frame_length * (j + 1);

            if frame_end > selection_start_ptm {
                //TODO: this can be improved
                //if is_ac3 {
                start_offset_pts = selection_start_ptm as i32 - frame_start as i32;
                start_byte_offset =
                    a.offset + j * packet_lenght as u32 - if is_lpcm { 3 } else { 0 };
                //} else if is_lpcm{
                //    start_offset_pts = 0;
                //    start_byte_offset = a.offset + ;
                //}

                break 'outer;
            }
        }
    }

    let mut audioframevobus = Vec::new();

    let mut sz = 0;
    let last_i = vobus.len() - 1;
    for v in vobus.iter().enumerate() {
        let is_last_audio_vobu = v.0 == last_audio_vobu_idx;
        let aua = v.1.v.streams.iter().find(|e| e.id == real_stream_idx);
        if aua.is_none() {
            eprintln!(
                "WARNING: Found a VOBU without audio: {}  ({} / {})",
                v.1.i, v.0, last_i
            );
            continue;
        }
        let aua = aua.unwrap();

        // dbg!(aua.packets.abs_packet_cnt);
        let real_demuxed_size = aua.packets.total_bytes
            - if is_lpcm {
                aua.packets.abs_packet_cnt * 3
            } else {
                0
            };

        let mut demuxed_size = real_demuxed_size;
        let cut_front = if v.0 == first_audio_vobu_idx {
            start_byte_offset
        } else {
            0
        };
        let mut cut_back = real_demuxed_size;
        demuxed_size -= cut_front;

        if is_last_audio_vobu {
            let endpos = sz + demuxed_size;
            let tomuch = endpos % packet_lenght as u32;
            demuxed_size -= tomuch;
            cut_back -= tomuch;
        }

        audioframevobus.push(XAudioFrameVobuInfo {
            sector_start: v.1.v.sector_start,
            demuxed_absolute_offset: sz,
            real_real_demuxed_size: aua.packets.total_bytes,
            real_demuxed_size,
            demuxed_size,
            cut_front: cut_front as _,
            cut_back: cut_back as _,
        });
        sz += demuxed_size;
    }
    let total_stream_size = audioframevobus.iter().fold(0, |a, b| a + b.demuxed_size);
    assert_eq!(total_stream_size % packet_lenght as u32, 0);
    let frame_cnt = total_stream_size / packet_lenght as u32;

    AudioFramesInfo {
        reader: CacheSeekReader::new(AudioFrameReader {
            reader,
            frame_vobu_info: audioframevobus,
            stream_id: real_stream_idx,
            seek_offset: 0,
        }),
        ac3_fingerprint,
        frame_length: packet_lenght as _,
        frame_cnt,
        pts_cutoff_start: start_offset_pts as i64,
        pts_cut_end: 0,

        samples_per_frame: samples_per_frame as _,
        lpcm_quant: lpcm_quant as _,
        lpcm_sample_rate: lpcm_samplerate as _,
        lpcm_channels: lpcm_channels as _,
    }
}

#[derive(Clone, Copy, Debug)]
struct SelectedPayload {
    sector_start: u32,
    byte_start: u64,
    byte_end: u64,
    demuxed_size: u32,
}

#[derive(Clone, Copy, Debug)]
struct TimedFrameCandidate {
    range_id: usize,
    payload_run_id: usize,
    byte_start: u64,
    output_start_pts: i64,
    range_start_pts: i64,
    range_end_pts: i64,
}

fn pts_to_samples(pts: i64, sample_rate: i64) -> i64 {
    (pts * sample_rate).div_euclid(90_000)
}

fn build_placements(
    candidates: &[TimedFrameCandidate],
    frame_length: usize,
    sample_rate: i64,
) -> Vec<AudioFramePlacement> {
    let mut placements = Vec::new();
    let mut previous_candidate: Option<&TimedFrameCandidate> = None;
    let mut previous_copy_end = i64::MIN;
    let mut previous_range = usize::MAX;
    for (source_frame, candidate) in candidates.iter().enumerate() {
        if candidate.range_id != previous_range {
            previous_copy_end = pts_to_samples(candidate.range_start_pts, sample_rate);
            previous_range = candidate.range_id;
        }

        let output_start_sample = pts_to_samples(candidate.output_start_pts, sample_rate);
        let range_start_sample = pts_to_samples(candidate.range_start_pts, sample_rate);
        let range_end_sample = pts_to_samples(candidate.range_end_pts, sample_rate);
        let copy_start_sample = output_start_sample
            .max(range_start_sample)
            .max(previous_copy_end);
        let copy_end_sample = (output_start_sample + 1536).min(range_end_sample);
        let has_preroll = previous_candidate.is_some_and(|previous| {
            previous.range_id == candidate.range_id
                && previous.payload_run_id == candidate.payload_run_id
                && previous.byte_start + frame_length as u64 == candidate.byte_start
                && previous.output_start_pts + 2880 == candidate.output_start_pts
        });

        if copy_start_sample < copy_end_sample {
            placements.push(AudioFramePlacement {
                source_frame: source_frame as u32,
                output_start_sample,
                copy_start_sample,
                copy_end_sample,
                has_preroll,
            });
            previous_copy_end = copy_end_sample;
        }
        previous_candidate = Some(candidate);
    }
    placements
}

pub fn timed_ac3_frames_init(
    mut reader: CacheSeekReader<ProperDvdReader>,
    index: &IndexedVts,
    ranges: &[VobuRange],
    audio: u8,
) -> Result<TimedAudioFramesInfo, AudioDemuxError> {
    if ranges.is_empty() {
        return Err(AudioDemuxError("No VOBUs were selected"));
    }

    let stream_id = audio + 0x80;
    // FullVtsVideo defines the clip length from indexed MPEG-2 frames. NAV-only
    // padding VOBUs must therefore not extend the audio clip.
    let sequence = ranges
        .iter()
        .flat_map(|&(from, to)| from..=to)
        .find_map(|vobu_index| {
            index
                .vobus
                .get(vobu_index as usize)?
                .gops
                .first()
                .map(|gop| &gop.sequence_header)
        })
        .ok_or(AudioDemuxError("Selected ranges contain no video frames"))?;
    if sequence.fr_num == 0 {
        return Err(AudioDemuxError("Invalid DVD video frame rate"));
    }
    let frame_duration_numerator = 90_000_u64 * sequence.fr_den as u64;
    if frame_duration_numerator % sequence.fr_num as u64 != 0 {
        return Err(AudioDemuxError("Unsupported DVD video frame rate"));
    }
    let video_frame_duration_pts = (frame_duration_numerator / sequence.fr_num as u64) as i64;

    let first_access_unit = ranges
        .iter()
        .flat_map(|&(from, to)| from..=to)
        .find_map(|vobu_index| {
            let vobu = index.vobus.get(vobu_index as usize)?;
            let stream = vobu.streams.iter().find(|stream| stream.id == stream_id)?;
            let unit = stream.packets.know_units.first()?;
            Some((vobu, stream, unit.offset))
        })
        .ok_or(AudioDemuxError(
            "Selected ranges contain no AC-3 access units",
        ))?;

    let mut first_payload = Vec::with_capacity(first_access_unit.1.packets.total_bytes as usize);
    reader
        .seek(SeekFrom::Start(
            first_access_unit.0.sector_start as u64 * 2048,
        ))
        .map_err(|_| AudioDemuxError("Failed to seek to the first AC-3 VOBU"))?;
    demux_audio(
        &mut reader,
        first_access_unit.1.packets.total_bytes as usize,
        &mut first_payload,
        stream_id,
        false,
    )
    .map_err(|_| AudioDemuxError("Failed to demux the first AC-3 VOBU"))?;
    let first_offset = first_access_unit.2 as usize;
    if first_offset >= first_payload.len() {
        return Err(AudioDemuxError("Invalid AC-3 access unit offset"));
    }
    let (frame_length, ac3_fingerprint) =
        determine_packet_length_ac3(&mut first_payload[first_offset..]);
    let sample_rate = ac3_fingerprint.1 as i64;

    let mut payloads = Vec::new();
    let mut candidates = Vec::new();
    let mut payload_bytes = 0_u64;
    let mut payload_run_ends = Vec::new();
    let mut output_pts = 0_i64;

    for (range_id, &(from, to)) in ranges.iter().enumerate() {
        if from > to || to as usize >= index.vobus.len() {
            return Err(AudioDemuxError("Invalid VOBU range"));
        }

        let range_start_pts = output_pts;
        let candidate_start = candidates.len();
        let first_vobu = &index.vobus[from as usize];
        let mut ptm_offset = range_start_pts - first_vobu.first_ptm as i64;
        let mut previous_vobu_end = None;
        let mut payload_run_id = None;

        for vobu_index in from..=to {
            let vobu = &index.vobus[vobu_index as usize];
            let duration = vobu
                .gops
                .iter()
                .map(|gop| gop.frames.len() as i64)
                .sum::<i64>()
                * video_frame_duration_pts;
            if let Some(previous_end) = previous_vobu_end {
                // Rebase PTM discontinuities while retaining packet timing within
                // each continuous run, as the FFmpeg DVD demuxer does.
                if previous_end != vobu.first_ptm {
                    ptm_offset += previous_end as i64 - vobu.first_ptm as i64;
                }
            }

            if let Some(stream) = vobu.streams.iter().find(|stream| stream.id == stream_id) {
                // A VOBU without this stream breaks the byte stream. An access
                // unit may span adjacent audio VOBUs, but never such a gap.
                let current_run_id = *payload_run_id.get_or_insert_with(|| {
                    payload_run_ends.push(payload_bytes);
                    payload_run_ends.len() - 1
                });
                let vobu_byte_start = payload_bytes;
                let vobu_byte_end = payload_bytes + stream.packets.total_bytes as u64;
                payloads.push(SelectedPayload {
                    sector_start: vobu.sector_start,
                    byte_start: vobu_byte_start,
                    byte_end: vobu_byte_end,
                    demuxed_size: stream.packets.total_bytes,
                });

                for unit in &stream.packets.know_units {
                    for frame in 0..unit.frame_cnt as u64 {
                        candidates.push(TimedFrameCandidate {
                            range_id,
                            payload_run_id: current_run_id,
                            byte_start: vobu_byte_start
                                + unit.offset as u64
                                + frame * frame_length as u64,
                            output_start_pts: unit.pts as i64 + ptm_offset + frame as i64 * 2880,
                            range_start_pts,
                            range_end_pts: 0,
                        });
                    }
                }
                payload_bytes = vobu_byte_end;
                payload_run_ends[current_run_id] = payload_bytes;
            } else {
                payload_run_id = None;
            }
            output_pts += duration;
            previous_vobu_end = Some(vobu.last_ptm);
        }

        let range_end_pts = output_pts;
        for candidate in &mut candidates[candidate_start..] {
            candidate.range_end_pts = range_end_pts;
        }
        candidates.retain(|candidate| {
            candidate.range_id != range_id
                || candidate.byte_start + frame_length as u64
                    <= payload_run_ends[candidate.payload_run_id]
        });
    }

    candidates.sort_by_key(|candidate| {
        (
            candidate.range_id,
            candidate.payload_run_id,
            candidate.byte_start,
        )
    });
    candidates.dedup_by_key(|candidate| {
        (
            candidate.range_id,
            candidate.payload_run_id,
            candidate.byte_start,
        )
    });
    if candidates.is_empty() {
        return Err(AudioDemuxError(
            "Selected ranges contain no complete AC-3 frames",
        ));
    }

    let mut frame_vobu_info: Vec<XAudioFrameVobuInfo> = Vec::new();
    let mut source_offset = 0_u32;
    let mut payload_index = 0_usize;
    for candidate in &candidates {
        let frame_end = candidate.byte_start + frame_length as u64;
        let mut position = candidate.byte_start;
        while position < frame_end {
            while payload_index < payloads.len() && payloads[payload_index].byte_end <= position {
                payload_index += 1;
            }
            let payload = payloads.get(payload_index).ok_or(AudioDemuxError(
                "AC-3 frame extends beyond selected payload",
            ))?;
            if position < payload.byte_start {
                return Err(AudioDemuxError("AC-3 frame crosses a payload gap"));
            }

            let piece_end = frame_end.min(payload.byte_end);
            let cut_front = (position - payload.byte_start) as usize;
            let cut_back = (piece_end - payload.byte_start) as usize;
            let piece_size = (piece_end - position) as u32;

            if let Some(previous) = frame_vobu_info.last_mut() {
                if previous.sector_start == payload.sector_start
                    && previous.cut_back == cut_front
                    && previous.demuxed_absolute_offset + previous.demuxed_size == source_offset
                {
                    previous.cut_back = cut_back;
                    previous.demuxed_size += piece_size;
                    source_offset += piece_size;
                    position = piece_end;
                    continue;
                }
            }

            frame_vobu_info.push(XAudioFrameVobuInfo {
                sector_start: payload.sector_start,
                demuxed_absolute_offset: source_offset,
                real_real_demuxed_size: payload.demuxed_size,
                real_demuxed_size: payload.demuxed_size,
                demuxed_size: piece_size,
                cut_front,
                cut_back,
            });
            source_offset += piece_size;
            position = piece_end;
        }
    }

    let expected_size = candidates.len() as u64 * frame_length as u64;
    if source_offset as u64 != expected_size {
        return Err(AudioDemuxError("Failed to assemble complete AC-3 frames"));
    }

    let placements = build_placements(&candidates, frame_length, sample_rate);

    if placements.is_empty() {
        return Err(AudioDemuxError(
            "Selected ranges contain no AC-3 frames on their timeline",
        ));
    }

    let frame_cnt = candidates.len() as u32;
    Ok(TimedAudioFramesInfo {
        frames: AudioFramesInfo {
            reader: CacheSeekReader::new(AudioFrameReader {
                reader,
                frame_vobu_info,
                stream_id,
                seek_offset: 0,
            }),
            ac3_fingerprint,
            frame_cnt,
            frame_length: frame_length as u32,
            pts_cutoff_start: 0,
            pts_cut_end: 0,
            samples_per_frame: 1536,
            lpcm_quant: 0,
            lpcm_sample_rate: 0,
            lpcm_channels: 0,
        },
        placements,
        num_samples: pts_to_samples(output_pts, sample_rate),
    })
}

#[cfg(test)]
mod tests {
    use super::{build_placements, AudioFramePlacement, TimedFrameCandidate};

    #[test]
    fn clips_frames_and_leaves_timestamp_gaps_for_silence() {
        let candidates = [
            TimedFrameCandidate {
                range_id: 0,
                payload_run_id: 0,
                byte_start: 0,
                output_start_pts: -2880,
                range_start_pts: 0,
                range_end_pts: 9000,
            },
            TimedFrameCandidate {
                range_id: 0,
                payload_run_id: 0,
                byte_start: 768,
                output_start_pts: 0,
                range_start_pts: 0,
                range_end_pts: 9000,
            },
            TimedFrameCandidate {
                range_id: 0,
                payload_run_id: 0,
                byte_start: 1536,
                output_start_pts: 2880,
                range_start_pts: 0,
                range_end_pts: 9000,
            },
            TimedFrameCandidate {
                range_id: 0,
                payload_run_id: 1,
                byte_start: 3072,
                output_start_pts: 8640,
                range_start_pts: 0,
                range_end_pts: 9000,
            },
        ];

        assert_eq!(
            build_placements(&candidates, 768, 48_000),
            vec![
                AudioFramePlacement {
                    source_frame: 1,
                    output_start_sample: 0,
                    copy_start_sample: 0,
                    copy_end_sample: 1536,
                    has_preroll: true,
                },
                AudioFramePlacement {
                    source_frame: 2,
                    output_start_sample: 1536,
                    copy_start_sample: 1536,
                    copy_end_sample: 3072,
                    has_preroll: true,
                },
                AudioFramePlacement {
                    source_frame: 3,
                    output_start_sample: 4608,
                    copy_start_sample: 4608,
                    copy_end_sample: 4800,
                    has_preroll: false,
                },
            ]
        );
    }

    #[test]
    fn clips_preroll_at_each_selected_range_boundary() {
        let candidates = [
            TimedFrameCandidate {
                range_id: 0,
                payload_run_id: 0,
                byte_start: 0,
                output_start_pts: 0,
                range_start_pts: 0,
                range_end_pts: 9000,
            },
            TimedFrameCandidate {
                range_id: 1,
                payload_run_id: 1,
                byte_start: 768,
                output_start_pts: 8500,
                range_start_pts: 9000,
                range_end_pts: 18_000,
            },
        ];

        assert_eq!(
            build_placements(&candidates, 768, 48_000),
            vec![
                AudioFramePlacement {
                    source_frame: 0,
                    output_start_sample: 0,
                    copy_start_sample: 0,
                    copy_end_sample: 1536,
                    has_preroll: false,
                },
                AudioFramePlacement {
                    source_frame: 1,
                    output_start_sample: 4533,
                    copy_start_sample: 4800,
                    copy_end_sample: 6069,
                    has_preroll: false,
                },
            ]
        );
    }
}

fn determine_packet_length_ac3(audioshi: &mut [u8]) -> (usize, (i32, i32, i32)) {
    unsafe {
        let (mut flagso, mut sample_rate, mut bit_rate) = (0, 0, 0);
        let packet_lenght = a52::a52_syncinfo(
            audioshi.as_mut_ptr(),
            &mut flagso,
            &mut sample_rate,
            &mut bit_rate,
        );
        assert_ne!(packet_lenght, 0);
        (packet_lenght as _, (flagso, sample_rate, bit_rate))
    }
}
