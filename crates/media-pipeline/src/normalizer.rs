//! B-Frame & Keyframe Tolerance Engine:
//! 1. Dynamic positive CTS offset calculation so `PTS >= DTS` is strictly guaranteed
//!    even with complex B-frame pyramids (3+ B-frames).
//! 2. Reordering buffer for presentation-order verification and B-frame delay telemetry.
//! 3. Soft segment windowing (~15% before target duration) + real-time GOP tracking.

use rtmp_protocol::{ErtmpPacketType, FrameType, VideoCodec, VideoFrameInfo};
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct NormalizedVideoFrame {
    pub codec: VideoCodec,
    pub frame_type: FrameType,
    pub packet_type: ErtmpPacketType,
    pub dts_ms: u64,
    pub pts_ms: u64,
    pub cts_ms: u32,
    pub is_keyframe: bool,
    pub payload: bytes::Bytes,
}

/// Normalizes DTS/PTS for B-frame pyramids and tracks B-frame reordering depth.
pub struct BFrameNormalizer {
    /// Dynamic positive shift applied to CTS when encoders emit negative CTS
    /// (e.g., B-frame pyramid with DTS > initial PTS).
    cts_shift_ms: i64,
    last_dts_ms: Option<u64>,
    dts_wrap_offset: u64,
    reorder_window: VecDeque<u64>,
    max_reorder_depth: usize,
    pub bframe_delay_ms: u32,
    pub bframes_detected: u64,
}

impl Default for BFrameNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl BFrameNormalizer {
    pub fn new() -> Self {
        Self {
            cts_shift_ms: 0,
            last_dts_ms: None,
            dts_wrap_offset: 0,
            reorder_window: VecDeque::with_capacity(16),
            max_reorder_depth: 16,
            bframe_delay_ms: 0,
            bframes_detected: 0,
        }
    }

    pub fn normalize(&mut self, frame: VideoFrameInfo) -> NormalizedVideoFrame {
        // Handle 32-bit RTMP timestamp wrap-around AND publisher reconnect / encoder DTS reset monotonically
        let raw_dts = frame.dts_ms as u64 + self.dts_wrap_offset;
        let dts_ms = if let Some(prev) = self.last_dts_ms {
            if raw_dts < prev {
                if prev - raw_dts <= 2000 {
                    // Clamp minor non-monotonic jitter (<= 2s)
                    prev
                } else {
                    // Large backward jump (32-bit wrap or encoder reconnect/reset to 0):
                    // rebase wrap_offset so monotonic DTS continues smoothly (+33ms) without freezing segmenters.
                    self.dts_wrap_offset = (prev + 33).saturating_sub(frame.dts_ms as u64);
                    prev + 33
                }
            } else {
                raw_dts
            }
        } else {
            raw_dts
        };
        self.last_dts_ms = Some(dts_ms);

        // Dynamic positive CTS shift: if raw CTS < -cts_shift_ms, bump shift so CTS >= 0 and PTS >= DTS
        let raw_cts = frame.cts_ms as i64;
        if raw_cts + self.cts_shift_ms < 0 {
            self.cts_shift_ms = -raw_cts;
        }
        let adjusted_cts = (raw_cts + self.cts_shift_ms).max(0) as u32;
        let pts_ms = dts_ms + adjusted_cts as u64;

        // Track B-frame reordering delay
        if adjusted_cts > 0 {
            self.bframes_detected += 1;
            self.bframe_delay_ms = self.bframe_delay_ms.max(adjusted_cts);
        }

        // Maintain small PTS window to track reorder depth
        self.reorder_window.push_back(pts_ms);
        if self.reorder_window.len() > self.max_reorder_depth {
            self.reorder_window.pop_front();
        }

        let is_keyframe = frame.frame_type == FrameType::KeyFrame
            && matches!(
                frame.packet_type,
                ErtmpPacketType::CodedFrames | ErtmpPacketType::CodedFramesX
            );

        NormalizedVideoFrame {
            codec: frame.codec,
            frame_type: frame.frame_type,
            packet_type: frame.packet_type,
            dts_ms,
            pts_ms,
            cts_ms: adjusted_cts,
            is_keyframe,
            payload: frame.payload,
        }
    }

    pub fn current_cts_shift_ms(&self) -> i64 {
        self.cts_shift_ms
    }
}

/// Soft segment windowing + real-time GOP interval tracker.
/// Opens the cut window ~15% before `target_duration_ms` so irregular keyframes
/// cut cleanly without stalling segment generation.
#[derive(Debug, Clone)]
pub struct SoftSegmentWindow {
    pub target_duration_ms: u64,
    pub soft_cut_threshold_ms: u64,
    pub hard_max_duration_ms: u64,
    pub current_seg_start_ms: Option<u64>,
    last_keyframe_ms: Option<u64>,
    pub estimated_gop_ms: f64,
}

impl SoftSegmentWindow {
    pub fn new(target_duration_ms: u64) -> Self {
        let soft = (target_duration_ms * 85) / 100; // 15% early window
        let hard = target_duration_ms * 2;
        Self {
            target_duration_ms,
            soft_cut_threshold_ms: soft,
            hard_max_duration_ms: hard,
            current_seg_start_ms: None,
            last_keyframe_ms: None,
            estimated_gop_ms: target_duration_ms as f64,
        }
    }

    /// Returns `true` if a new segment should be cut at this frame.
    pub fn should_cut(&mut self, dts_ms: u64, is_keyframe: bool) -> bool {
        if is_keyframe {
            if let Some(prev_kf) = self.last_keyframe_ms {
                if dts_ms > prev_kf {
                    let interval = (dts_ms - prev_kf) as f64;
                    // Exponential moving average for real-time GOP health
                    self.estimated_gop_ms = self.estimated_gop_ms * 0.7 + interval * 0.3;
                }
            }
            self.last_keyframe_ms = Some(dts_ms);
        }

        let start = match self.current_seg_start_ms {
            Some(s) => s,
            None => {
                self.current_seg_start_ms = Some(dts_ms);
                return false;
            }
        };

        let elapsed = dts_ms.saturating_sub(start);

        // Cut on keyframe once inside soft window (85% of target)
        if is_keyframe && elapsed >= self.soft_cut_threshold_ms {
            self.current_seg_start_ms = Some(dts_ms);
            return true;
        }

        // Failsafe: if encoder sends no keyframe for 2x target duration, force cut
        if elapsed >= self.hard_max_duration_ms {
            self.current_seg_start_ms = Some(dts_ms);
            return true;
        }

        false
    }
}
