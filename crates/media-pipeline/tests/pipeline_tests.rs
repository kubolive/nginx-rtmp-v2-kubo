use bytes::Bytes;
use media_pipeline::{
    build_clearkey_license_json, generate_master_playlist, parse_dvr_index_filename,
    parse_timeshift_filename, render_mpd, serve_dash_init, serve_dash_segment, AbrRendition,
    BFrameNormalizer, DashManifestParams, DrmConfig, DrmManager, DvrEngine, Fmp4Sample,
    KeyStorageMode, LlHlsConfig, LlHlsMuxer, MpegTsMuxer, NormalizedVideoFrame, SoftSegmentWindow,
};
use rtmp_protocol::{
    parse_video_tag, AudioCodec, ErtmpPacketType, FrameType, PublisherRegistry, StreamKey,
    VideoCodec, VideoFrameInfo,
};

#[test]
fn test_bframe_reordering_guarantees_pts_gte_dts() {
    let mut normalizer = BFrameNormalizer::new();
    let raw_frames = vec![
        (0u32, 80i32, FrameType::KeyFrame),
        (33, 133, FrameType::InterFrame),
        (66, -33, FrameType::InterFrame),
        (100, -67, FrameType::InterFrame),
        (133, 33, FrameType::InterFrame),
        (166, 0, FrameType::InterFrame),
    ];

    for (dts, cts, ft) in raw_frames {
        let info = VideoFrameInfo {
            codec: VideoCodec::H265,
            frame_type: ft,
            packet_type: ErtmpPacketType::CodedFrames,
            is_enhanced: true,
            dts_ms: dts,
            cts_ms: cts,
            payload: Bytes::from_static(&[0x01, 0x02, 0x03]),
        };
        let norm = normalizer.normalize(info);
        assert!(norm.pts_ms >= norm.dts_ms);
    }

    assert!(normalizer.current_cts_shift_ms() >= 67);
    assert!(normalizer.bframes_detected > 0);
}

#[test]
fn test_soft_segment_windowing_handles_irregular_keyframes() {
    let mut win = SoftSegmentWindow::new(4000);
    assert!(!win.should_cut(0, true));
    assert!(!win.should_cut(2000, true));
    assert!(win.should_cut(3500, true));
    assert!(win.should_cut(11500, false));
}

#[test]
fn test_ertmp_h265_and_av1_demuxing() {
    let mut pkt = vec![0x91, b'h', b'v', b'c', b'1', 0x00, 0x00, 0x28, 0xAA, 0xBB];
    let info = parse_video_tag(1000, Bytes::from(pkt)).expect("valid hvc1 tag");
    assert_eq!(info.codec, VideoCodec::H265);
    assert_eq!(info.frame_type, FrameType::KeyFrame);
    assert_eq!(info.cts_ms, 40);

    pkt = vec![0x93, b'a', b'v', b'0', b'1', 0xDE, 0xAD];
    let av1 = parse_video_tag(2000, Bytes::from(pkt)).expect("valid av01 tag");
    assert_eq!(av1.codec, VideoCodec::Av1);
    assert_eq!(av1.cts_ms, 0);
}

#[test]
fn test_multi_protocol_hls_ts_llhls_and_dash_clearkey() {
    let mut cfg = DrmConfig::default();
    cfg.enabled = true;
    cfg.clearkey_enabled = false;
    cfg.frags_per_key = 2;
    cfg.key_ttl_ms = 1500;
    cfg.sign_key_uri = true;

    let mut llhls = LlHlsMuxer::new(
        "live",
        "multi1",
        LlHlsConfig {
            target_segment_ms: 1000,
            part_target_ms: 300,
            window_size: 6,
            time_based_naming: false,
        },
    );
    llhls.drm = DrmManager::new("live", "multi1", cfg);
    llhls.set_sequence_header(VideoCodec::H264, 1280, 720, &[0x01, 0x64, 0x00, 0x1F]);

    let mut mpegts = MpegTsMuxer::new("live", "multi1", 1000, 6);
    let mut norm = BFrameNormalizer::new();

    for i in 0..80u32 {
        let dts = i * 33;
        let ft = if i % 30 == 0 {
            FrameType::KeyFrame
        } else {
            FrameType::InterFrame
        };
        let f = norm.normalize(VideoFrameInfo {
            codec: VideoCodec::H264,
            frame_type: ft,
            packet_type: ErtmpPacketType::CodedFrames,
            is_enhanced: false,
            dts_ms: dts,
            cts_ms: 0,
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x10, 0x65, 0x88, 0x84, 0x21]),
        });
        llhls.push_video_frame(&f, 1734100000 + (dts as u64 / 1000));
        mpegts.push_video_frame(&f, &mut llhls.drm);
    }

    // 1. Traditional HLS index.m3u8 + .ts + AES-128 + ms-TTL HMAC URI
    let now_ms = 1_734_100_050_000u64;
    let ts_m3u8 = mpegts.render_playlist(&llhls.drm, now_ms, "127.0.0.1");
    assert!(ts_m3u8.contains("#EXT-X-VERSION:3"));
    assert!(ts_m3u8.contains("#EXT-X-KEY:METHOD=AES-128"));
    assert!(ts_m3u8.contains("seg_1.ts"));
    let ts_seg = mpegts.get_segment(1).expect("ts seg 1");
    assert_eq!(ts_seg.len() % 16, 0);

    // 2. LL-HLS master_ll.m3u8 + init.mp4 + .part.m4s + AES-128-CBC + timestamp.key
    let ll_m3u8 = llhls.render_playlist(now_ms, "127.0.0.1");
    assert!(ll_m3u8.contains("#EXT-X-VERSION:9"));
    assert!(ll_m3u8.contains("#EXT-X-MAP:URI=\"init.mp4\""));
    assert!(ll_m3u8.contains("#EXT-X-KEY:METHOD=AES-128"));
    assert!(ll_m3u8.contains(".key?token="));
    assert!(!ll_m3u8.contains("com.apple.streamingkeydelivery"));
    let ll_seg = llhls.get_segment(1).expect("ll seg 1");
    assert_eq!(ll_seg.len() % 16, 0);
    // Key ID is epoch milliseconds (>= 1_700_000_000_000)
    assert!(llhls.drm.current_key_id().unwrap() >= 1_700_000_000_000);
    assert!(ll_m3u8.contains("#EXT-X-PART:DURATION="));
    assert!(ll_m3u8.contains("#EXT-X-PRELOAD-HINT:TYPE=PART"));
    assert!(!llhls.init_mp4.is_empty());

    // 3. MPEG-DASH clear by default
    let reps = vec![AbrRendition {
        stream_name: "multi1".into(),
        label: "720p".into(),
        bandwidth_bps: 2_500_000,
        width: 1280,
        height: 720,
        fps: 30.0,
        video_codec: VideoCodec::H264,
        audio_codec: AudioCodec::Aac,
    }];
    let mpd_clear = render_mpd(&DashManifestParams {
        app: "live",
        representations: &reps,
        start_number: 1,
        segment_duration_ms: 1000,
        segments: &[(1, 0, 1000, llhls.drm.dash_kid)],
        clearkey_enabled: false,
        dash_kid: llhls.drm.dash_kid,
    });
    assert!(!mpd_clear.contains("ContentProtection"));
    assert!(mpd_clear.contains("<SegmentTimeline>"));

    // 4. Enable DASH ClearKey cenc -> ContentProtection + CTR round-trip decrypt + rotation
    llhls.drm.config.clearkey_enabled = true;
    let mpd_cenc = render_mpd(&DashManifestParams {
        app: "live",
        representations: &reps,
        start_number: 1,
        segment_duration_ms: 1000,
        segments: &[(1, 0, 1000, llhls.drm.dash_kid)],
        clearkey_enabled: true,
        dash_kid: llhls.drm.dash_kid,
    });
    assert!(mpd_cenc.contains("value=\"cenc\""));
    assert!(mpd_cenc.contains("e2719d58-a985-b3c9-781a-b030af78d30e"));

    let dash_init = serve_dash_init(&llhls, &[0x01, 0x64]);
    assert!(dash_init.windows(4).any(|w| w == b"pssh"));
    assert!(dash_init.windows(4).any(|w| w == b"tenc"));

    let clear_seg = llhls.get_clear_segment(1).expect("clear fmp4 seg 1");
    let enc_seg = serve_dash_segment(&llhls, 1).expect("cenc seg 1");
    assert_ne!(clear_seg, enc_seg);
    assert!(enc_seg.windows(4).any(|w| w == b"senc"));
    assert!(enc_seg.windows(4).any(|w| w == b"saiz"));
    assert!(enc_seg.windows(4).any(|w| w == b"saio"));
    let license_json = build_clearkey_license_json(&llhls.drm.dash_kid, &llhls.drm.dash_key);
    assert!(license_json.contains("\"kty\":\"oct\""));

    // 5. Verify ClearKey rotation splits MPD into multiple Periods and retains previous key
    let kid1 = llhls.drm.prepare_dash_segment_key();
    llhls.drm.rotate_key_now();
    let kid2 = llhls.drm.prepare_dash_segment_key();
    assert_ne!(kid1, kid2);
    assert_eq!(llhls.drm.all_active_dash_keys().len(), 3); // initial + kid1 + kid2
    let mpd_rot = render_mpd(&DashManifestParams {
        app: "live",
        representations: &reps,
        start_number: 1,
        segment_duration_ms: 1000,
        segments: &[(1, 0, 1000, kid1), (2, 1000, 1000, kid2)],
        clearkey_enabled: true,
        dash_kid: kid2,
    });
    assert_eq!(mpd_rot.matches("<Period ").count(), 2);
}

#[test]
fn test_mkv_idx_dvr_recovery_catchup_and_timeshift() {
    let dir = std::env::temp_dir().join(format!("ngx_rtmp_rs_dvr_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let base_ms = 1_734_100_000_000u64;
    {
        let mut dvr = DvrEngine::new("live", "cam1", dir.clone());
        // Write 10 GOPs of 2000ms each, with a 1500ms gap before GOP 6 to trigger DISCONTINUITY
        for i in 0..10u64 {
            let extra_gap = if i >= 5 { 1500 } else { 0 };
            let start_ms = base_ms + i * 2000 + extra_gap;
            let samples = vec![
                Fmp4Sample {
                    duration_ms: 1000,
                    is_keyframe: true,
                    is_bframe: false,
                    cts_offset: 0,
                    data: Bytes::from(vec![0x65; 64]),
                },
                Fmp4Sample {
                    duration_ms: 1000,
                    is_keyframe: false,
                    is_bframe: false,
                    cts_offset: 0,
                    data: Bytes::from(vec![0x41; 32]),
                },
            ];
            dvr.write_gop(start_ms, 2000, &samples);
        }
        assert_eq!(dvr.gop_count(), 10);
    }

    // Recover from .idx on a fresh DvrEngine instance
    let mut recovered = DvrEngine::new("live", "cam1", dir.clone());
    assert_eq!(recovered.recover_from_disk(), 10);

    // Verify DVR Catchup VOD playlist
    assert_eq!(parse_dvr_index_filename("index_1734100000_1734100020.m3u8"), Some((1734100000, 1734100020)));
    let vod = recovered
        .build_vod_playlist(base_ms / 1000, (base_ms + 20_000) / 1000)
        .expect("VOD playlist");
    assert!(vod.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
    assert!(vod.contains("#EXT-X-DISCONTINUITY"));
    assert!(vod.contains("#EXT-X-ENDLIST"));
    assert!(vod.contains("/archive/live/cam1/seg_1734100000_00000001.m4s"));
    assert_eq!(media_pipeline::dvr::parse_archive_segment_seq("seg_1734100000_00000001.m4s"), Some(1));
    assert_eq!(media_pipeline::dvr::parse_archive_segment_seq("gop_1.m4s"), Some(1));

    // Verify Timeshift sliding window playlist
    assert_eq!(parse_timeshift_filename("index_5.m3u8"), Some(5));
    let ts_pl = recovered
        .build_timeshift_playlist(base_ms + 21_500, 5)
        .expect("Timeshift playlist");
    assert!(!ts_pl.contains("#EXT-X-ENDLIST"));
    assert!(ts_pl.contains("#EXT-X-MEDIA-SEQUENCE:"));

    // Verify /archive/.../gop_1.m4s on-the-fly fMP4 extraction from .mkv
    let fmp4_frag = recovered.read_archive_gop_fmp4(1).expect("archive gop 1 fmp4");
    assert!(fmp4_frag.windows(4).any(|w| w == b"moof"));
    assert!(fmp4_frag.windows(4).any(|w| w == b"mdat"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_abr_master_playlist_and_kick_replace() {
    let renditions = vec![
        AbrRendition {
            stream_name: "event_1080p".into(),
            label: "1080p".into(),
            bandwidth_bps: 4_500_000,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: VideoCodec::H265,
            audio_codec: AudioCodec::Aac,
        },
        AbrRendition {
            stream_name: "event_720p".into(),
            label: "720p".into(),
            bandwidth_bps: 2_200_000,
            width: 1280,
            height: 720,
            fps: 30.0,
            video_codec: VideoCodec::H264,
            audio_codec: AudioCodec::Aac,
        },
    ];

    let master = generate_master_playlist("live", &renditions);
    assert!(master.contains("RESOLUTION=1920x1080"));
    assert!(master.contains("hvc1.1.6.L120.90,mp4a.40.2"));
    assert!(master.contains("/live/event_720p/index.m3u8"));

    let reg = PublisherRegistry::new();
    let key = StreamKey::new("live", "event_1080p");
    assert_eq!(reg.register_publisher(&key, 101), None);
    assert_eq!(reg.register_publisher(&key, 202), Some(101));
    assert_eq!(reg.current_publisher(&key), Some(202));

    let _ = KeyStorageMode::RamOnly;
}

#[test]
fn test_dvr_backup_mirror_and_disk_cache() {
    let base = std::env::temp_dir().join("ngx_rtmp_rs_dvr_backup_test");
    let primary = base.join("primary");
    let backup = base.join("backup");
    let cache = base.join("cache");
    let _ = std::fs::remove_dir_all(&base);

    let mut dvr = DvrEngine::new("live", "cam2", base.clone());
    dvr.config.primary_dir = Some(primary.clone());
    dvr.config.backup_dir = Some(backup.clone());
    dvr.config.cache_dir = Some(cache.clone());
    dvr.config.cache_max_mb = 32;

    let samples = vec![
        Fmp4Sample {
            duration_ms: 2000,
            is_keyframe: true,
            is_bframe: false,
            cts_offset: 0,
            data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
        },
    ];
    dvr.write_gop(1_734_100_000_000, 2000, &samples);
    assert_eq!(dvr.gop_count(), 1);

    // Delete primary dir to force fallback to backup_dir, then verify cache_dir is populated
    let _ = std::fs::remove_dir_all(&primary);
    let frag = dvr.read_archive_gop_fmp4(1).expect("should fallback to backup_dir");
    assert!(frag.windows(4).any(|w| w == b"moof"));
    assert!(cache.join("live_cam2_gop_1.m4s").exists());

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn test_rtmp_watchdog_config_and_publish_stop() {
    let dir = std::env::temp_dir().join("ngx_rtmp_rs_watchdog_test");
    let _ = std::fs::remove_dir_all(&dir);
    let pipeline = media_pipeline::MediaPipeline::new(Some(dir.clone()));
    pipeline.update_rtmp_watchdog(4500, 9000).await;
    {
        let wd = pipeline.rtmp_watchdog.read().await;
        assert_eq!(wd.connect_timeout_ms, 4500);
        assert_eq!(wd.idle_timeout_ms, 9000);
    }
    let key = StreamKey::new("live", "wd1");
    let _ = pipeline.on_publish_start(&key, 55);
    assert!(pipeline.streams.contains_key("live/wd1"));
    pipeline.on_publish_stop(&key, 55);
    assert!(!pipeline.streams.contains_key("live/wd1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_llhls_fmp4_contains_aac_audio_track() {
    use media_pipeline::{build_init_mp4_av, build_media_fragment_av, AudioConfig, AudioSample};

    // AAC-LC, 44100 Hz, stereo => 0x12 0x10
    let cfg = AudioConfig::from_asc(&[0x12, 0x10]).expect("asc");
    assert_eq!(cfg.sample_rate, 44100);
    assert_eq!(cfg.channels, 2);

    let init = build_init_mp4_av(VideoCodec::H264, 1280, 720, &[], None, Some(&cfg));
    for tag in [&b"soun"[..], b"mp4a", b"esds", b"smhd"] {
        assert!(init.windows(4).any(|w| w == tag), "init.mp4 missing {:?}", tag);
    }
    assert_eq!(init.windows(4).filter(|w| *w == b"trex").count(), 2);

    let v = vec![Fmp4Sample {
        duration_ms: 33,
        is_keyframe: true,
        is_bframe: false,
        cts_offset: 0,
        data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
    }];
    let a = vec![
        AudioSample { dts_ms: 1000, data: Bytes::from_static(&[1, 2, 3]) },
        AudioSample { dts_ms: 1023, data: Bytes::from_static(&[4, 5]) },
    ];
    let frag = build_media_fragment_av(7, 1000, &v, &a, cfg.sample_rate);
    assert_eq!(frag.windows(4).filter(|w| *w == b"traf").count(), 2);
    // mdat holds video bytes followed by audio bytes
    let tail = &frag[frag.len() - 11..];
    assert_eq!(tail, &[0, 0, 0, 2, 0x65, 0x88, 1, 2, 3, 4, 5]);

    // Video-only fragments stay single-traf
    let vo = build_media_fragment_av(8, 1000, &v, &[], cfg.sample_rate);
    assert_eq!(vo.windows(4).filter(|w| *w == b"traf").count(), 1);
}

#[test]
fn test_hls_long_segment_targetduration_and_time_naming() {
    let mut ts = MpegTsMuxer::new("live", "cam_time", 4000, 6);
    ts.update_config(4000, 6, true);
    let mut drm = DrmManager::new("live", "cam_time", DrmConfig::default());

    // Push keyframe at 0ms, interframes up to 7500ms, then keyframe at 8000ms -> 8.0s segment (> 4s target)
    let kf0 = NormalizedVideoFrame {
        codec: VideoCodec::H264,
        frame_type: FrameType::KeyFrame,
        packet_type: ErtmpPacketType::CodedFrames,
        dts_ms: 0,
        pts_ms: 0,
        cts_ms: 0,
        is_keyframe: true,
        payload: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
    };
    let inter = NormalizedVideoFrame {
        codec: VideoCodec::H264,
        frame_type: FrameType::InterFrame,
        packet_type: ErtmpPacketType::CodedFrames,
        dts_ms: 3000,
        pts_ms: 3000,
        cts_ms: 0,
        is_keyframe: false,
        payload: Bytes::from_static(&[0, 0, 0, 2, 0x41, 0x9a]),
    };
    let kf2 = NormalizedVideoFrame {
        dts_ms: 8000,
        pts_ms: 8000,
        ..kf0.clone()
    };

    assert!(ts.push_video_frame(&kf0, &mut drm).is_none());
    assert!(ts.push_video_frame(&inter, &mut drm).is_none());
    let seg = ts.push_video_frame(&kf2, &mut drm).expect("cuts 8s segment");
    assert!(seg.filename.ends_with(".ts"));
    assert!(!seg.filename.starts_with("seg_"));
    assert!(ts.get_segment_by_name(&seg.filename).is_some());

    let m3u8 = ts.render_playlist(&drm, 1_700_000_000_000, "127.0.0.1");
    // EXT-X-TARGETDURATION must be >= 8 (actual segment duration), not 4
    assert!(m3u8.contains("#EXT-X-TARGETDURATION:8"));
    assert!(m3u8.contains(&seg.filename));
}

#[test]
fn test_abr_group_hd_sd_high_suffixes() {
    use media_pipeline::infer_abr_group;
    assert_eq!(infer_abr_group("ch1_hd"), "ch1");
    assert_eq!(infer_abr_group("ch1_sd"), "ch1");
    assert_eq!(infer_abr_group("ch1_high"), "ch1");
    assert_eq!(infer_abr_group("ch1_FHD"), "ch1");
    assert_eq!(infer_abr_group("ch1_1080p"), "ch1");
    assert_eq!(infer_abr_group("ch1"), "ch1");
}

#[test]
fn test_dvr_disabled_blocks_playlists_and_archive() {
    let dir = std::env::temp_dir().join("ngx_rtmp_rs_dvr_disabled_test");
    let _ = std::fs::remove_dir_all(&dir);
    let mut dvr = DvrEngine::new("live", "cam_off", dir.clone());
    let samples = vec![Fmp4Sample {
        duration_ms: 2000,
        is_keyframe: true,
        is_bframe: false,
        cts_offset: 0,
        data: Bytes::from_static(&[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
    }];
    dvr.write_gop(1_734_100_000_000, 2000, &samples);
    assert!(dvr.build_vod_playlist(1_734_100_000, 1_734_100_010).is_some());

    dvr.config.enabled = false;
    // When disabled but data remains, allow VOD playback with #EXT-X-ENDLIST
    let disabled_vod = dvr.build_vod_playlist(1_734_100_000, 1_734_100_010).unwrap();
    assert!(disabled_vod.contains("#EXT-X-ENDLIST"));
    let disabled_ts = dvr.build_timeshift_playlist(1_734_100_010_000, 10).unwrap();
    assert!(disabled_ts.contains("#EXT-X-ENDLIST"));
    assert!(dvr.read_archive_gop_fmp4(1).is_some());

    // After purge_all(), timeline and disk are cleared -> blocked
    dvr.purge_all();
    assert!(dvr.is_empty());
    assert!(dvr.build_vod_playlist(1_734_100_000, 1_734_100_010).is_none());
    assert!(dvr.build_timeshift_playlist(1_734_100_010_000, 10).is_none());
    assert!(dvr.read_archive_gop_fmp4(1).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_parse_h264_avcc_real_dimensions() {
    // Real 1280x720 High@L3.1 avcC (80x45 MBs, no crop)
    let avcc_720p: &[u8] = &[
        0x01, 0x64, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x19,
        0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50,
        0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
        0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x83, 0x19,
    ];
    assert_eq!(media_pipeline::parse_h264_avcc_dimensions(avcc_720p), Some((1280, 720)));

    // Real 1920x1080 High@L4.0 avcC (120x68 MBs with bottom crop = 8px -> 1080)
    let avcc_1080p: &[u8] = &[
        0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x19,
        0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78,
        0x02, 0x27, 0xE5, 0xC0, 0x44, 0x00, 0x00, 0x03,
        0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x60,
    ];
    assert_eq!(media_pipeline::parse_h264_avcc_dimensions(avcc_1080p), Some((1920, 1080)));
}

#[test]
fn test_ac3_eac3_opus_fmp4_and_standard_fmp4_hls() {
    use media_pipeline::{build_init_mp4_av, AudioConfig, LlHlsConfig, LlHlsMuxer};
    use rtmp_protocol::{parse_audio_tag, AudioCodec};

    // 1. E-RTMP AC-3 & E-AC-3 FourCC parsing
    let ac3_tag = Bytes::from_static(&[0x91, b'a', b'c', b'-', b'3', 0x0B, 0x77, 0x00]);
    let ac3_info = parse_audio_tag(100, ac3_tag).unwrap();
    assert_eq!(ac3_info.codec, AudioCodec::Ac3);
    assert_eq!(ac3_info.codec.hls_codec_string(), "ac-3");

    let eac3_tag = Bytes::from_static(&[0x91, b'e', b'c', b'-', b'3', 0x0B, 0x77, 0x01]);
    let eac3_info = parse_audio_tag(120, eac3_tag).unwrap();
    assert_eq!(eac3_info.codec, AudioCodec::Eac3);
    assert_eq!(eac3_info.codec.hls_codec_string(), "ec-3");

    // 2. Opus, AC-3, and E-AC-3 init.mp4 box generation
    let opus_cfg = AudioConfig::from_codec(AudioCodec::Opus, &[]).unwrap();
    let opus_init = build_init_mp4_av(VideoCodec::H264, 1280, 720, &[0x01, 0x64, 0x00, 0x1f], None, Some(&opus_cfg));
    assert!(opus_init.windows(4).any(|w| w == b"Opus"));
    assert!(opus_init.windows(4).any(|w| w == b"dOps"));

    let eac3_cfg = AudioConfig::from_codec(AudioCodec::Eac3, &[]).unwrap();
    let eac3_init = build_init_mp4_av(VideoCodec::H264, 1920, 1080, &[0x01, 0x64, 0x00, 0x28], None, Some(&eac3_cfg));
    assert!(eac3_init.windows(4).any(|w| w == b"ec-3"));
    assert!(eac3_init.windows(4).any(|w| w == b"dec3"));

    // 3. Standard HLS fMP4 playlist (fmp4.m3u8) without LL-HLS partial segments
    let mut muxer = LlHlsMuxer::new("live", "dolby", LlHlsConfig::default());
    muxer.set_audio_sequence_header_with_codec(AudioCodec::Eac3, &[]);
    let fmp4_m3u8 = muxer.render_fmp4_playlist(1_734_100_000_000, "127.0.0.1");
    assert!(fmp4_m3u8.contains("#EXT-X-VERSION:7"));
    assert!(fmp4_m3u8.contains("#EXT-X-MAP:URI=\"init.mp4\""));
    assert!(!fmp4_m3u8.contains("#EXT-X-PART"));
    assert!(!fmp4_m3u8.contains("#EXT-X-PRELOAD-HINT"));
}

#[test]
fn test_timeshift_rfc8216bis_discontinuity_and_delta_skip() {
    use media_pipeline::DvrEngine;

    let dir = std::env::temp_dir().join("ngx_rtmp_rs_timeshift_rfc8216bis");
    let _ = std::fs::remove_dir_all(&dir);
    let mut dvr = DvrEngine::new("live", "ts_test", dir.clone());
    dvr.config.enabled = true;
    dvr.config.timeshift_window_gops = 14;

    let base_ms = 1_765_864_800_000u64;
    let sample = vec![Fmp4Sample {
        duration_ms: 2000,
        is_keyframe: true,
        is_bframe: false,
        cts_offset: 0,
        data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
    }];

    // Write 16 GOPs; GOP 1 has a 5s gap (discontinuity) so it falls before the 14-GOP window (2..16)
    for i in 0..16u64 {
        let gap = if i >= 1 { 5000 } else { 0 };
        dvr.write_gop(base_ms + i * 2000 + gap, 2000, &sample);
    }

    let now_ms = base_ms + 16 * 2000 + 5000;
    // Anchor is T_latest (base_ms + 15*2000 + 5000); 26s window covers 14 GOPs (2..16), leaving GOP 1's discontinuity before window
    let full = dvr.build_live_dvr_playlist_opts(now_ms, 26, false).unwrap();
    assert!(full.contains("#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL="));
    assert!(full.contains("#EXT-X-START:TIME-OFFSET=-"));
    assert!(full.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1"));
    assert!(full.contains("#EXT-X-PROGRAM-DATE-TIME:"));

    let delta = dvr.build_live_dvr_playlist_opts(now_ms, 26, true).unwrap();
    assert!(delta.contains("#EXT-X-VERSION:9"));
    assert!(delta.contains("#EXT-X-SKIP:SKIPPED-SEGMENTS=4"));
    assert!(delta.contains("#EXT-X-MAP:URI=\"/archive/live/ts_test/init.mp4\""));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_dvr_deterministic_master_secret_and_encryption() {
    use media_pipeline::drm::{load_or_create_master_secret, DrmConfig, DrmManager, DVR_KEY_ID_FLAG};

    let dir = std::env::temp_dir().join("ngx_rtmp_rs_dvr_drm_test");
    let _ = std::fs::remove_dir_all(&dir);

    let secret1 = load_or_create_master_secret(&dir);
    let secret2 = load_or_create_master_secret(&dir);
    assert_eq!(secret1, secret2, "master_secret must persist identically across reloads");

    let mut cfg = DrmConfig::default();
    cfg.enabled = true;
    cfg.frags_per_key = 5;
    cfg.sign_key_uri = true;
    cfg.key_ttl_ms = 60_000;
    cfg.master_secret = secret1;

    let mgr = DrmManager::new("live", "drm_cam", cfg.clone());
    let mut dvr = DvrEngine::new("live", "drm_cam", dir.clone());
    let sample = vec![Fmp4Sample {
        duration_ms: 2000,
        is_keyframe: true,
        is_bframe: false,
        cts_offset: 0,
        data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
    }];
    let epoch_ms = 1_765_864_800_000u64;
    dvr.write_gop(epoch_ms, 2000, &sample);

    let now_ms = epoch_ms + 3_600_000; // 1 hour later
    let pl = dvr
        .build_live_dvr_playlist_with_drm(now_ms, 60, false, Some((&mgr, "127.0.0.1")))
        .unwrap();
    assert!(pl.contains("#EXT-X-KEY:METHOD=AES-128,URI=\"/keys/live/drm_cam/"));
    assert!(pl.contains("?token="));
    assert!(pl.contains("&exp="));

    let kid = mgr.dvr_key_slot_for_epoch(epoch_ms);
    assert_ne!(kid & DVR_KEY_ID_FLAG, 0);

    // Simulate cold restart with a fresh DrmManager using the persisted master_secret
    let mgr_reloaded = DrmManager::new("live", "drm_cam", cfg);
    let key = mgr_reloaded.get_key(kid).expect("reloaded manager must derive DVR key");
    let clear = dvr.read_archive_gop_fmp4(1).unwrap();
    let enc = dvr.read_archive_gop_fmp4_with_drm(1, Some(&mgr_reloaded)).unwrap();
    assert_ne!(clear, enc);
    let dec = DrmManager::decrypt_segment(&key, kid, &enc).unwrap();
    assert_eq!(dec.as_slice(), clear.as_ref());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_app_blocks_overrides_and_strict_allowlist() {
    use media_pipeline::router::{AppConfig, AppsRegistryConfig, MediaPipeline};
    use rtmp_protocol::StreamKey;

    let dir = std::env::temp_dir().join("ngx_rtmp_rs_app_blocks_test");
    let _ = std::fs::remove_dir_all(&dir);
    let pipe = MediaPipeline::new(Some(dir.clone()));

    pipe.update_apps_config(AppsRegistryConfig {
        strict_allowlist: true,
        apps: vec![AppConfig {
            name: "api".to_string(),
            dvr_enabled: Some(false),
            drm_enabled: Some(true),
            clearkey_enabled: None,
            allow_publish_ips: vec!["127.0.0.1".to_string()],
            publish_token: Some("sec123".to_string()),
        }],
    })
    .await;

    let unlisted = StreamKey::new("random", "cam1");
    assert!(!pipe.is_publish_allowed(&unlisted, "127.0.0.1"));

    let bad_ip = StreamKey::new("api", "cam1?token=sec123");
    assert!(!pipe.is_publish_allowed(&bad_ip, "1.2.3.4"));

    let bad_tok = StreamKey::new("api", "cam1?token=wrong");
    assert!(!pipe.is_publish_allowed(&bad_tok, "127.0.0.1"));

    let ok_key = StreamKey::new("api", "cam1?token=sec123");
    assert!(pipe.is_publish_allowed(&ok_key, "127.0.0.1"));

    let ctx = pipe.on_publish_start(&ok_key, 99);
    assert!(!ctx.dvr.read().await.config.enabled);
    assert!(ctx.llhls.read().await.drm.config.enabled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_memory_leak_regressions_dts_reset_and_unbounded_buffers() {
    use media_pipeline::router::MediaPipeline;
    use rtmp_protocol::{
        AudioCodec, AudioFrameInfo, ErtmpPacketType, FrameType, MediaFrame, RawRtmpMessage,
        RtmpHeader, StreamKey, VideoCodec, VideoFrameInfo,
    };

    let dir = std::env::temp_dir().join("ngx_rtmp_rs_memleak_reg_test");
    let _ = std::fs::remove_dir_all(&dir);
    let pipe = MediaPipeline::new(Some(dir.clone()));
    let key = StreamKey::new("live", "leak_cam");

    // Session 1 publishes at t = 3,600,000 ms (1 hour uptime)
    let ctx = pipe.on_publish_start(&key, 1);
    let mk_raw = |ts: u32, mtype: u8| RawRtmpMessage {
        header: RtmpHeader {
            csid: 6,
            timestamp: ts,
            message_len: 16,
            message_type: mtype,
            message_stream_id: 1,
        },
        payload: Bytes::from_static(&[0x17, 0x01, 0, 0, 0, 0, 0, 0, 2, 0x65, 0x88]),
    };

    pipe.ingest_media(
        &key,
        MediaFrame::Video(VideoFrameInfo {
            codec: VideoCodec::H264,
            is_enhanced: false,
            frame_type: FrameType::KeyFrame,
            packet_type: ErtmpPacketType::CodedFrames,
            dts_ms: 3_600_000,
            cts_ms: 0,
            payload: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
        }),
        mk_raw(3_600_000, 9),
    )
    .await;

    // Session 2 reconnects (Kick & Replace) and resets encoder DTS back to 0..10_000 ms
    let _ = pipe.on_publish_start(&key, 2);
    assert!(pipe.is_session_kicked(1));

    for i in 0..12u32 {
        let ts = i * 1000;
        let is_kf = i % 2 == 0;
        pipe.ingest_media(
            &key,
            MediaFrame::Video(VideoFrameInfo {
                codec: VideoCodec::H264,
                is_enhanced: false,
                frame_type: if is_kf { FrameType::KeyFrame } else { FrameType::InterFrame },
                packet_type: ErtmpPacketType::CodedFrames,
                dts_ms: ts,
                cts_ms: 0,
                payload: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
            }),
            mk_raw(ts, 9),
        )
        .await;
    }

    // Must have cut segments after reconnect instead of freezing DTS at 3,600,000 and buffering infinitely
    let seg_count = ctx.llhls.read().await.segments_snapshot().len();
    assert!(seg_count >= 2, "expected segments to cut after DTS reset, got {seg_count}");

    // Even with DVR enabled (default), audio-only flood must stay capped at <= 1500 samples
    for i in 0..2000u32 {
        pipe.ingest_media(
            &key,
            MediaFrame::Audio(AudioFrameInfo {
                codec: AudioCodec::Opus,
                is_enhanced: false,
                is_sequence_header: false,
                dts_ms: 20_000 + i * 20,
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
            }),
            mk_raw(20_000 + i * 20, 8),
        )
        .await;
    }
    assert!(ctx.gop_audio_samples.read().await.len() <= 1500);

    // Turning DVR off must immediately free gop_samples & gop_audio_samples and keep them empty
    let mut off_cfg = media_pipeline::dvr::DvrConfig::default();
    off_cfg.enabled = false;
    pipe.update_dvr_config(off_cfg).await;
    for i in 0..200u32 {
        pipe.ingest_media(
            &key,
            MediaFrame::Audio(AudioFrameInfo {
                codec: AudioCodec::Opus,
                is_enhanced: false,
                is_sequence_header: false,
                dts_ms: 70_000 + i * 20,
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
            }),
            mk_raw(70_000 + i * 20, 8),
        )
        .await;
    }
    assert!(ctx.gop_samples.read().await.is_empty(), "gop_samples leaked while DVR disabled");
    assert!(ctx.gop_audio_samples.read().await.is_empty(), "gop_audio_samples leaked while DVR disabled");

    // Stopping publisher must clean up streams and abr_groups
    pipe.on_publish_stop(&key, 2);
    assert!(pipe.streams.is_empty());
    assert!(pipe.abr_groups.is_empty(), "abr_groups leaked after publish stop");

    let _ = std::fs::remove_dir_all(&dir);
}
