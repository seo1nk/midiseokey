//! AVAssetWriter behind [`MovieWriter`]: H.264 on the video hardware, fed from
//! memory that the graphics processor has drawn into.
#![allow(unsafe_code)] // AVFoundation, CoreMedia and CoreVideo calls are isolated here.
use super::MovieFormat;
use crate::controller::VIDEO_FPS;
use crate::error::UiError;
use crate::offscreen::{Picture, VideoRenderer, VideoSize};
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus,
    AVFileTypeMPEG4, AVFileTypeQuickTimeMovie, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
    AVVideoAverageBitRateKey, AVVideoCodecKey, AVVideoCodecTypeH264,
    AVVideoColorPrimaries_ITU_R_709_2, AVVideoColorPrimariesKey, AVVideoColorPropertiesKey,
    AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey,
    AVVideoMaxKeyFrameIntervalKey, AVVideoProfileLevelH264HighAutoLevel, AVVideoProfileLevelKey,
    AVVideoTransferFunction_ITU_R_709_2, AVVideoTransferFunctionKey, AVVideoWidthKey,
    AVVideoYCbCrMatrix_ITU_R_709_2, AVVideoYCbCrMatrixKey,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescription, CMAudioFormatDescriptionCreate,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMSampleBuffer, CMTime,
    kCMBlockBufferAssureMemoryNowFlag,
};
use objc2_core_video::{
    CVAttachmentMode, CVPixelBuffer, CVPixelBufferPool, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferTransferFunctionKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVImageBufferYCbCrMatrixKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::Duration;

type Settings = NSDictionary<NSString, AnyObject>;

fn failed(what: &str) -> UiError {
    UiError::Video(format!("macOS could not {what}"))
}

/// One video file with a picture track and a sound track that start together.
/// Without [`Self::finish`] it is abandoned.
pub(super) struct MovieWriter {
    writer: Retained<AVAssetWriter>,
    pictures: Retained<AVAssetWriterInput>,
    frames: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    sounds: Retained<AVAssetWriterInput>,
    sound_format: CFRetained<CMAudioFormatDescription>,
    renderer: VideoRenderer,
    format: MovieFormat,
    sample_rate: i32,
    pictures_done: i64,
    samples_done: i64,
}

impl MovieWriter {
    pub fn create(
        path: &Path,
        format: MovieFormat,
        size: VideoSize,
        sample_rate: u32,
    ) -> Result<Self, UiError> {
        let renderer = VideoRenderer::new(size)?;
        // SAFETY: The settings hold the types that AVFoundation documents, and
        // it checks them before the inputs are made. Everything is used from
        // this thread only.
        autoreleasepool(|_| unsafe {
            let url = NSURL::from_file_path(path).ok_or_else(|| failed("use this file name"))?;
            let kind = match format {
                MovieFormat::Mov => AVFileTypeQuickTimeMovie,
                MovieFormat::Mp4 => AVFileTypeMPEG4,
            };
            let kind = kind.ok_or_else(|| failed("write this kind of file"))?;
            let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&url, kind)
                .map_err(|error| UiError::Video(error.localizedDescription().to_string()))?;
            // Playback can start before the whole file has arrived.
            writer.setShouldOptimizeForNetworkUse(true);
            let pictures = input(&writer, AVMediaTypeVideo, &*picture_settings(size)?)?;
            let sounds = input(
                &writer,
                AVMediaTypeAudio,
                &sound_settings(format, sample_rate),
            )?;
            let frames = AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                &pictures,
                Some(&frame_settings(size)),
            );
            let sound_format = sound_format(format, sample_rate)?;
            if !writer.startWriting() {
                return Err(reason(&writer));
            }
            writer.startSessionAtSourceTime(CMTime::new(0, 1));
            Ok(Self {
                writer,
                pictures,
                frames,
                sounds,
                sound_format,
                renderer,
                format,
                sample_rate: i32::try_from(sample_rate).unwrap_or(i32::MAX),
                pictures_done: 0,
                samples_done: 0,
            })
        })
    }

    /// Whether [`Self::picture`] can be called. macOS lays sound and pictures
    /// down in turn, so pictures may have to wait for sound that comes later
    /// than they do, and the other way round. Whoever waits for one of them
    /// must keep offering the other.
    pub fn takes_pictures(&self) -> bool {
        // SAFETY: A plain read.
        unsafe { self.pictures.isReadyForMoreMediaData() }
    }

    /// Whether [`Self::sound`] can be called.
    pub fn takes_sound(&self) -> bool {
        // SAFETY: A plain read.
        unsafe { self.sounds.isReadyForMoreMediaData() }
    }

    /// Tells why nothing is taken any more, if something went wrong.
    pub fn check(&self) -> Result<(), UiError> {
        // SAFETY: A plain read.
        if unsafe { self.writer.status() } == AVAssetWriterStatus::Writing {
            Ok(())
        } else {
            Err(reason(&self.writer))
        }
    }

    /// Appends the next picture. It lasts for one sixtieth of a second.
    pub fn picture(&mut self, picture: &Picture) -> Result<(), UiError> {
        // SAFETY: The pool belongs to this file, and the picture is complete
        // before the encoder reads it.
        autoreleasepool(|_| unsafe {
            let pool = self
                .frames
                .pixelBufferPool()
                .ok_or_else(|| reason(&self.writer))?;
            let mut frame: *mut CVPixelBuffer = std::ptr::null_mut();
            CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut frame));
            let frame = NonNull::new(frame)
                .map(|frame| CFRetained::from_raw(frame))
                .ok_or_else(|| failed("reserve a video frame"))?;
            // The colors are meant as they are. Naming them alike on both
            // sides keeps the encoder from converting them.
            for (key, value) in [
                (
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
                (
                    kCVImageBufferYCbCrMatrixKey,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ] {
                frame.set_attachment(key, value, CVAttachmentMode::ShouldPropagate);
            }
            self.renderer.draw_frame(picture, &frame)?;
            let time = CMTime::new(self.pictures_done, VIDEO_FPS as i32);
            if !self
                .frames
                .appendPixelBuffer_withPresentationTime(&frame, time)
            {
                return Err(reason(&self.writer));
            }
            self.pictures_done += 1;
            Ok(())
        })
    }

    /// Appends sound, left and right in turn. An empty stretch adds nothing.
    pub fn sound(&mut self, samples: &[f32]) -> Result<(), UiError> {
        if samples.is_empty() {
            return Ok(());
        }
        let bytes: Vec<u8> = match self.format {
            // Exactly what a WAV file would hold.
            MovieFormat::Mov => samples.iter().flat_map(|&s| msk_audio::pcm24(s)).collect(),
            MovieFormat::Mp4 => samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
        };
        let count = samples.len() / 2;
        autoreleasepool(|_| {
            let time = self.samples_done;
            let buffer = sound_buffer(&bytes, count, &self.sound_format, time, self.sample_rate)?;
            // SAFETY: The buffer is complete and in the announced format.
            if !unsafe { self.sounds.appendSampleBuffer(&buffer) } {
                return Err(reason(&self.writer));
            }
            self.samples_done += count as i64;
            Ok(())
        })
    }

    /// No more sound comes, so no picture has to wait for it.
    pub fn end_sound(&mut self) {
        // SAFETY: Nothing is appended after this.
        unsafe { self.sounds.markAsFinished() };
    }

    /// Completes the file, after [`Self::end_sound`]. Returns false if cancelled.
    pub fn finish(&mut self, cancel: &AtomicBool) -> Result<bool, UiError> {
        let (done, finished) = sync_channel::<()>(1);
        // SAFETY: Nothing is appended after this, and the block only signals.
        autoreleasepool(|_| unsafe {
            self.pictures.markAsFinished();
            self.writer
                .endSessionAtSourceTime(CMTime::new(self.pictures_done, VIDEO_FPS as i32));
            let block = RcBlock::new(move || {
                let _ = done.try_send(());
            });
            self.writer.finishWritingWithCompletionHandler(&block);
        });
        // Moving the index to the front rewrites a long file.
        while finished.recv_timeout(Duration::from_millis(5)) == Err(RecvTimeoutError::Timeout) {
            if cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
        }
        // SAFETY: Reading the outcome after the end is always allowed.
        if unsafe { self.writer.status() } == AVAssetWriterStatus::Completed {
            Ok(true)
        } else {
            Err(reason(&self.writer))
        }
    }
}

impl Drop for MovieWriter {
    fn drop(&mut self) {
        // SAFETY: Only a file that is still being written can be abandoned.
        unsafe {
            if self.writer.status() == AVAssetWriterStatus::Writing {
                self.writer.cancelWriting();
            }
        }
    }
}

fn reason(writer: &AVAssetWriter) -> UiError {
    // SAFETY: A plain read.
    unsafe { writer.error() }.map_or_else(
        || failed("write the video"),
        |error| {
            let mut text = error.localizedDescription().to_string();
            if !text.ends_with(['.', '。']) {
                text.push('.');
            }
            let why = error.localizedFailureReason();
            UiError::Video(why.map_or(text.clone(), |why| format!("{text} {why}")))
        },
    )
}

/// # Safety
/// The settings must hold the documented types.
unsafe fn input(
    writer: &AVAssetWriter,
    media: Option<&'static AVMediaType>,
    settings: &Settings,
) -> Result<Retained<AVAssetWriterInput>, UiError> {
    let media = media.ok_or_else(|| failed("write this kind of file"))?;
    // SAFETY: As promised by the caller. Without this check AVFoundation would
    // throw an exception.
    unsafe {
        if !writer.canApplyOutputSettings_forMediaType(Some(settings), media) {
            return Err(failed("encode in this format"));
        }
        let input =
            AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(media, Some(settings));
        input.setExpectsMediaDataInRealTime(false);
        if !writer.canAddInput(&input) {
            return Err(failed("write this kind of file"));
        }
        writer.addInput(&input);
        Ok(input)
    }
}

fn number(value: u32) -> Retained<AnyObject> {
    NSNumber::new_u32(value).into()
}

fn picture_settings(size: VideoSize) -> Result<Retained<Settings>, UiError> {
    let (width, height) = size.pixels();
    // YouTube asks for 12 and 68 Mbps at 60 pictures per second. Thin bright
    // lines on a dark background need more than that at the smaller size.
    let bits = match size {
        VideoSize::FullHd => 24_000_000,
        VideoSize::UltraHd => 68_000_000,
    };
    let missing = || failed("encode H.264");
    // SAFETY: These constants exist since macOS 10.13. Each is checked anyway.
    unsafe {
        let text = |value: Option<&'static NSString>| -> Result<Retained<AnyObject>, UiError> {
            Ok(value.ok_or_else(missing)?.into())
        };
        let color = NSDictionary::from_retained_objects(
            &[
                AVVideoColorPrimariesKey.ok_or_else(missing)?,
                AVVideoTransferFunctionKey.ok_or_else(missing)?,
                AVVideoYCbCrMatrixKey.ok_or_else(missing)?,
            ],
            &[
                text(AVVideoColorPrimaries_ITU_R_709_2)?,
                text(AVVideoTransferFunction_ITU_R_709_2)?,
                text(AVVideoYCbCrMatrix_ITU_R_709_2)?,
            ],
        );
        let compression = NSDictionary::from_retained_objects(
            &[
                AVVideoAverageBitRateKey.ok_or_else(missing)?,
                AVVideoExpectedSourceFrameRateKey.ok_or_else(missing)?,
                AVVideoMaxKeyFrameIntervalKey.ok_or_else(missing)?,
                AVVideoProfileLevelKey.ok_or_else(missing)?,
            ],
            &[
                number(bits),
                number(VIDEO_FPS),
                number(VIDEO_FPS * 2),
                text(AVVideoProfileLevelH264HighAutoLevel)?,
            ],
        );
        Ok(NSDictionary::from_retained_objects(
            &[
                AVVideoCodecKey.ok_or_else(missing)?,
                AVVideoWidthKey.ok_or_else(missing)?,
                AVVideoHeightKey.ok_or_else(missing)?,
                AVVideoColorPropertiesKey.ok_or_else(missing)?,
                AVVideoCompressionPropertiesKey.ok_or_else(missing)?,
            ],
            &[
                text(AVVideoCodecTypeH264)?,
                number(width as u32),
                number(height as u32),
                color.into(),
                compression.into(),
            ],
        ))
    }
}

/// The keys are the documented values of AVFAudio's constants, spelled out to
/// avoid linking one more framework.
fn sound_settings(format: MovieFormat, rate: u32) -> Retained<Settings> {
    let text = NSString::from_str;
    let mut keys = vec![
        text("AVFormatIDKey"),
        text("AVNumberOfChannelsKey"),
        text("AVSampleRateKey"),
    ];
    let mut values = Vec::new();
    match format {
        MovieFormat::Mov => {
            keys.extend([
                text("AVLinearPCMBitDepthKey"),
                text("AVLinearPCMIsFloatKey"),
                text("AVLinearPCMIsBigEndianKey"),
                text("AVLinearPCMIsNonInterleaved"),
            ]);
            values.extend([kAudioFormatLinearPCM, 2, rate, 24, 0, 0, 0].map(number));
        }
        MovieFormat::Mp4 => {
            keys.push(text("AVEncoderBitRateKey"));
            values.extend([kAudioFormatMPEG4AAC, 2, aac_rate(rate), 320_000].map(number));
        }
    }
    let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    NSDictionary::from_retained_objects(&keys, &values)
}

/// AAC at 320 kbps takes 44.1 or 48 kHz. macOS converts other rates.
fn aac_rate(rate: u32) -> u32 {
    if rate % 11_025 == 0 { 44_100 } else { 48_000 }
}

fn frame_settings(size: VideoSize) -> Retained<Settings> {
    let (width, height) = size.pixels();
    // The documented values of CoreVideo's constants, which are not NSStrings.
    let keys = [
        "PixelFormatType",
        "Width",
        "Height",
        "MetalCompatibility",
        "IOSurfaceProperties",
    ]
    .map(NSString::from_str);
    NSDictionary::from_retained_objects(
        &keys.each_ref().map(|key| &**key),
        &[
            number(kCVPixelFormatType_32BGRA),
            number(width as u32),
            number(height as u32),
            NSNumber::new_bool(true).into(),
            NSDictionary::<NSString, AnyObject>::new().into(),
        ],
    )
}

fn sound_format(
    format: MovieFormat,
    rate: u32,
) -> Result<CFRetained<CMAudioFormatDescription>, UiError> {
    let (flag, bytes) = match format {
        MovieFormat::Mov => (kAudioFormatFlagIsSignedInteger, 3),
        MovieFormat::Mp4 => (kAudioFormatFlagIsFloat, 4),
    };
    let mut layout = AudioStreamBasicDescription {
        mSampleRate: rate.into(),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: flag | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 2 * bytes,
        mFramesPerPacket: 1,
        mBytesPerFrame: 2 * bytes,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 8 * bytes,
        mReserved: 0,
    };
    let mut description: *const CMAudioFormatDescription = std::ptr::null();
    // SAFETY: The layout is complete, and a new description comes with its
    // reference.
    unsafe {
        CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&mut layout),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            None,
            NonNull::from(&mut description),
        );
        NonNull::new(description.cast_mut()).map(|d| CFRetained::from_raw(d))
    }
    .ok_or_else(|| failed("describe the sound"))
}

fn sound_buffer(
    bytes: &[u8],
    count: usize,
    format: &CMAudioFormatDescription,
    start: i64,
    rate: i32,
) -> Result<CFRetained<CMSampleBuffer>, UiError> {
    let missing = || failed("reserve memory for the sound");
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    let mut buffer: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: CoreMedia allocates `bytes.len()` bytes and copies exactly those.
    // Both new objects come with their references.
    unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            std::ptr::null_mut(),
            bytes.len(),
            None,
            std::ptr::null(),
            0,
            bytes.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        let block = NonNull::new(block)
            .map(|block| CFRetained::from_raw(block))
            .ok_or_else(missing)?;
        let source = NonNull::from(bytes).cast();
        if CMBlockBuffer::replace_data_bytes(source, &block, 0, bytes.len()) != 0 {
            return Err(missing());
        }
        CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            None,
            &block,
            format,
            count as isize,
            CMTime::new(start, rate),
            std::ptr::null(),
            NonNull::from(&mut buffer),
        );
        NonNull::new(buffer)
            .map(|buffer| CFRetained::from_raw(buffer))
            .ok_or_else(missing)
    }
}
