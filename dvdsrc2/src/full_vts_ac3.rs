use std::{
    ffi::{c_void, CStr, CString},
    io::{Read, Seek, SeekFrom},
    sync::{Arc, Mutex},
};

use const_str::cstr;
use dvdsrccommon::{
    audio_demuxing::{
        timed_ac3_frames_init, AudioFramePlacement, AudioFramesInfo, TimedAudioFramesInfo,
    },
    bindings::a52,
};
use vapoursynth4_rs::{
    core::CoreRef,
    ffi::{VSAudioChannels, VS_AUDIO_FRAME_SAMPLES},
    frame::{AudioFrame, Frame, FrameContext},
    key,
    map::MapRef,
    node::{ActivationReason, Dependencies, Filter, FilterMode},
    AudioInfo,
};

use crate::{add_audio_props, open_dvd_vobus};

struct FullFilterMutStuff {
    timed: TimedAudioFramesInfo,
    a52_decoder: *mut a52::a52_state_t,
    drc_scale: f32,
    buffer: Vec<u8>,
}

impl Drop for FullFilterMutStuff {
    fn drop(&mut self) {
        unsafe {
            a52::a52_free(self.a52_decoder);
        }
    }
}

pub struct FullVtsFilterAc3 {
    ai: AudioInfo,
    channel_map: Vec<usize>,
    mut_stuff: Arc<Mutex<FullFilterMutStuff>>,
}

impl Filter for FullVtsFilterAc3 {
    type Error = CString;
    type FrameType = AudioFrame;
    type FilterData = ();

    fn create(
        input: MapRef<'_>,
        output: MapRef<'_>,
        _data: Option<Box<Self::FilterData>>,
        mut core: CoreRef,
    ) -> Result<(), Self::Error> {
        unsafe {
            let drc_scale = input.get_float(key!(c"drc_scale"), 0).unwrap_or(0.0);
            if !(0.0..=1.0).contains(&drc_scale) {
                return Err(c"drc_scale must be between 0.0 and 1.0".into());
            }

            let open_dvd_vobus = open_dvd_vobus(input)?;
            let reader = open_dvd_vobus.reader;
            let audio = input
                .get_int(key!(c"audio"), 0)
                .expect("Failed to get audio");

            let timed = timed_ac3_frames_init(
                reader,
                &open_dvd_vobus.indexed,
                &open_dvd_vobus.ranges,
                audio as _,
            )
            .map_err(|error| CString::new(error.to_string()).unwrap())?;

            let flags = timed.frames.ac3_fingerprint.0 as u32;
            let (num_channels, channel_layout, channel_map) = if flags == a52::A52_STEREO {
                (2, 3, vec![0, 1])
            } else if flags == a52::A52_3F2R + a52::A52_LFE {
                (
                    6,
                    (1 << VSAudioChannels::FrontLeft as u32)
                        + (1 << VSAudioChannels::FrontRight as u32)
                        + (1 << VSAudioChannels::FrontCenter as u32)
                        + (1 << VSAudioChannels::LowFrequency as u32)
                        + (1 << VSAudioChannels::SideLeft as u32)
                        + (1 << VSAudioChannels::SideRight as u32),
                    vec![1, 3, 2, 0, 4, 5],
                )
            } else if flags == a52::A52_3F2R {
                (
                    5,
                    (1 << VSAudioChannels::FrontLeft as u32)
                        + (1 << VSAudioChannels::FrontRight as u32)
                        + (1 << VSAudioChannels::FrontCenter as u32)
                        + (1 << VSAudioChannels::SideLeft as u32)
                        + (1 << VSAudioChannels::SideRight as u32),
                    vec![0, 2, 1, 3, 4],
                )
            } else {
                unreachable!();
            };
            {
                let num_samples = timed.num_samples;
                let num_frames = (num_samples + VS_AUDIO_FRAME_SAMPLES as i64 - 1)
                    / VS_AUDIO_FRAME_SAMPLES as i64;

                let ai = AudioInfo {
                    format: vapoursynth4_rs::ffi::VSAudioFormat {
                        sample_type: vapoursynth4_rs::ffi::VSSampleType::Float,
                        bits_per_sample: 32,
                        bytes_per_sample: 4,
                        num_channels,
                        channel_layout,
                    },
                    sample_rate: timed.frames.ac3_fingerprint.1,
                    num_samples,
                    num_frames: num_frames as i32,
                };

                let a52_decoder = a52::a52_init(0);
                assert!(!a52_decoder.is_null());
                let mutdata = FullFilterMutStuff {
                    a52_decoder,
                    drc_scale: drc_scale as f32,
                    buffer: vec![0u8; timed.frames.frame_length as usize],
                    timed,
                };
                let filter = FullVtsFilterAc3 {
                    ai: ai.clone(),
                    channel_map,
                    mut_stuff: Arc::new(Mutex::new(mutdata)),
                };

                let deps = [];

                let mut output = output;
                let output = &mut output;

                core.create_audio_filter(
                    output,
                    cstr!("FullVtsAc3"),
                    &ai,
                    filter,
                    Dependencies::new(&deps).unwrap(),
                );

                Ok(())
            }
        }
    }

    fn get_frame(
        &self,
        n: i32,
        _activation_reason: ActivationReason,
        _frame_data: *mut *mut c_void,
        _ctx: FrameContext,
        core: CoreRef,
    ) -> Result<Option<AudioFrame>, Self::Error> {
        unsafe {
            let mut stuff = self.mut_stuff.lock().unwrap();
            let mut buffer = stuff.buffer.clone();
            let sample_start = n as i64 * VS_AUDIO_FRAME_SAMPLES as i64;
            let sample_count =
                (self.ai.num_samples - sample_start).min(VS_AUDIO_FRAME_SAMPLES as i64) as i32;
            let sample_end = sample_start + sample_count as i64;
            let first_placement = stuff
                .timed
                .placements
                .partition_point(|placement| placement.copy_end_sample <= sample_start);
            let placements: Vec<AudioFramePlacement> = stuff.timed.placements[first_placement..]
                .iter()
                .copied()
                .take_while(|placement| placement.copy_start_sample < sample_end)
                .collect();

            let mut newframe = core.new_audio_frame(&self.ai.format, sample_count, None);
            add_audio_props(
                n as _,
                newframe.properties_mut().unwrap(),
                &stuff.timed.frames,
            );

            let channel_cnt = self.ai.format.num_channels;
            let wps: Vec<*mut f32> = (0..channel_cnt)
                .map(|e| newframe.channel_mut(e) as *mut f32)
                .collect();
            for write_ptr in &wps {
                std::ptr::write_bytes(*write_ptr, 0, sample_count as usize);
            }

            let drc_scale = &mut stuff.drc_scale as *mut f32;
            let mut last_decoded_source: Option<u32> = None;
            for placement in placements {
                if last_decoded_source.and_then(|source| source.checked_add(1))
                    != Some(placement.source_frame)
                {
                    a52::a52_free(stuff.a52_decoder);
                    stuff.a52_decoder = a52::a52_init(0);
                    assert!(!stuff.a52_decoder.is_null());

                    if placement.has_preroll {
                        let _ = decode_source_frame(
                            stuff.a52_decoder,
                            placement.source_frame - 1,
                            &mut stuff.timed.frames,
                            &mut buffer,
                            &self.channel_map,
                            drc_scale,
                        )?;
                    }
                }

                let Some(decoded) = decode_source_frame(
                    stuff.a52_decoder,
                    placement.source_frame,
                    &mut stuff.timed.frames,
                    &mut buffer,
                    &self.channel_map,
                    drc_scale,
                )?
                else {
                    last_decoded_source = None;
                    continue;
                };
                let copy_start = placement.copy_start_sample.max(sample_start);
                let copy_end = placement.copy_end_sample.min(sample_end);
                let source_start = (copy_start - placement.output_start_sample) as usize;
                let destination_start = (copy_start - sample_start) as usize;
                let copy_length = (copy_end - copy_start) as usize;
                for channel in 0..channel_cnt as usize {
                    std::ptr::copy_nonoverlapping(
                        decoded[channel * 1536 + source_start..].as_ptr(),
                        wps[channel].add(destination_start),
                        copy_length,
                    );
                }
                last_decoded_source = Some(placement.source_frame);
            }
            Ok(Some(newframe))
        }
    }

    const NAME: &'static CStr = cstr!("FullVtsAc3");
    const ARGS: &'static CStr =
        cstr!("path:data;vts:int;audio:int;ranges:int[]:opt;domain:int:opt;drc_scale:float:opt");
    const RETURN_TYPE: &'static CStr = cstr!("clip:anode;");
    const FILTER_MODE: FilterMode = FilterMode::Unordered;
}

fn decode_source_frame(
    a52_decoder: *mut a52::a52_state_t,
    source_frame: u32,
    ac3info: &mut AudioFramesInfo,
    buffer: &mut [u8],
    channel_map: &[usize],
    drc_scale: *mut f32,
) -> Result<Option<Vec<f32>>, CString> {
    ac3info
        .reader
        .seek(SeekFrom::Start(
            source_frame as u64 * ac3info.frame_length as u64,
        ))
        .map_err(|_| c"Failed to seek in the AC-3 stream")?;
    ac3info
        .reader
        .read_exact(&mut buffer[..ac3info.frame_length as usize])
        .map_err(|_| c"Failed to read an AC-3 frame")?;

    unsafe {
        let (mut flags, mut sample_rate, mut bit_rate) = (0, 0, 0);
        let sync_length = a52::a52_syncinfo(
            buffer.as_mut_ptr(),
            &mut flags,
            &mut sample_rate,
            &mut bit_rate,
        );
        if sync_length == 0 {
            // Seamless DVD boundaries can advertise duplicate or partial AC-3
            // access units. Leave their scheduled interval as silence.
            return Ok(None);
        }
        if sync_length != ac3info.frame_length as i32
            || flags != ac3info.ac3_fingerprint.0
            || sample_rate != ac3info.ac3_fingerprint.1
            || bit_rate != ac3info.ac3_fingerprint.2
        {
            return Err(c"Inconsistent AC-3 stream parameters".into());
        }

        let mut decode_flags = flags;
        let mut level = 1.0;
        if a52::a52_frame(
            a52_decoder,
            buffer.as_mut_ptr(),
            &mut decode_flags,
            &mut level,
            0.0,
        ) != 0
        {
            return Ok(None);
        }

        a52::a52_dynrng(a52_decoder, Some(adjust_drc), drc_scale.cast());

        let samples = a52::a52_samples(a52_decoder);
        let mut decoded = vec![0.0_f32; channel_map.len() * 1536];
        for block in 0..6 {
            if a52::a52_block(a52_decoder) != 0 {
                return Ok(None);
            }
            for (channel, source_channel) in channel_map.iter().copied().enumerate() {
                for sample in 0..256 {
                    decoded[channel * 1536 + block * 256 + sample] =
                        *samples.add(source_channel * 256 + sample);
                }
            }
        }
        Ok(Some(decoded))
    }
}

unsafe extern "C" fn adjust_drc(compression: f32, data: *mut c_void) -> f32 {
    compression.powf(unsafe { *data.cast::<f32>() })
}
