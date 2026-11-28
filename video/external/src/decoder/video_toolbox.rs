use super::avc::{AvcConfiguration, frame_dependency};
use super::openh264::{H264Decoder, OpenH264Codec};
use crate::decoder::VideoDecoder;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, Type};
use objc2_core_media::{
    CMBlockBuffer, CMSampleBuffer, CMTime, CMVideoFormatDescription,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, kCMBlockBufferAssureMemoryNowFlag,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};
use ruffle_render::bitmap::{Bitmap, BitmapFormat};
use ruffle_video::error::Error;
use ruffle_video::frame::{DecodedFrame, EncodedFrame, FrameDependency};
use std::cell::OnceCell;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::slice;

pub(crate) struct OpenH264Fallback {
    load: Box<dyn Fn() -> Result<OpenH264Codec, String>>,
    codec: OnceCell<Result<OpenH264Codec, String>>,
}

impl OpenH264Fallback {
    pub(crate) fn new(load: impl Fn() -> Result<OpenH264Codec, String> + 'static) -> Self {
        Self {
            load: Box::new(load),
            codec: OnceCell::new(),
        }
    }

    fn decoder(&self, configuration: &[u8]) -> Result<H264Decoder, Error> {
        let codec =
            self.codec.get_or_init(&self.load).as_ref().map_err(|err| {
                Error::DecoderError(format!("Could not load OpenH264: {err}").into())
            })?;
        let mut decoder = H264Decoder::new(codec)?;
        decoder.configure_decoder(configuration)?;
        Ok(decoder)
    }
}

enum ActiveDecoder {
    Hardware(VideoToolbox),
    Software {
        decoder: H264Decoder,
        waiting_for_keyframe: bool,
    },
}

pub(crate) struct MacH264Decoder {
    fallback: Option<Rc<OpenH264Fallback>>,
    active: Option<ActiveDecoder>,
    configuration: Vec<u8>,
    length_size: usize,
}

impl MacH264Decoder {
    pub(crate) fn new(fallback: Option<Rc<OpenH264Fallback>>) -> Self {
        Self {
            fallback,
            active: None,
            configuration: Vec::new(),
            length_size: 0,
        }
    }
}

impl VideoDecoder for MacH264Decoder {
    fn configure_decoder(&mut self, data: &[u8]) -> Result<(), Error> {
        let configuration = AvcConfiguration::parse(data)?;
        self.active = None;
        self.length_size = configuration.length_size;
        self.active = Some(match VideoToolbox::new(&configuration, true) {
            Ok(decoder) => {
                tracing::info!("Using VideoToolbox hardware decoding for H.264");
                self.configuration.clear();
                self.configuration.extend_from_slice(data);
                ActiveDecoder::Hardware(decoder)
            }
            Err(error) => {
                let Some(fallback) = &self.fallback else {
                    return Err(error);
                };
                tracing::info!(
                    "Using OpenH264 because VideoToolbox hardware decoding is unavailable: {error}"
                );
                ActiveDecoder::Software {
                    decoder: fallback.decoder(data)?,
                    waiting_for_keyframe: false,
                }
            }
        });
        Ok(())
    }

    fn preload_frame(&mut self, frame: EncodedFrame<'_>) -> Result<FrameDependency, Error> {
        frame_dependency(frame.data, self.length_size)
    }

    fn decode_frame_dyn(
        &mut self,
        frame: EncodedFrame<'_>,
        callback: &mut dyn FnMut(DecodedFrame<'_>),
    ) -> Result<(), Error> {
        if let Some(ActiveDecoder::Hardware(decoder)) = &mut self.active {
            match decoder.decode(frame.data) {
                Ok(bitmap) => {
                    callback(bitmap);
                    return Ok(());
                }
                Err(Error::DecoderNoOutputFrame) => return Err(Error::DecoderNoOutputFrame),
                Err(error) => {
                    let Some(fallback) = &self.fallback else {
                        return Err(error);
                    };
                    tracing::warn!(
                        "VideoToolbox failed; switching to OpenH264 at a keyframe: {error}"
                    );
                    self.active = None;
                    self.active = Some(ActiveDecoder::Software {
                        decoder: fallback.decoder(&self.configuration)?,
                        waiting_for_keyframe: true,
                    });
                }
            }
        }

        let Some(ActiveDecoder::Software {
            decoder,
            waiting_for_keyframe,
        }) = &mut self.active
        else {
            return Err(Error::DecoderError("AVC decoder is not configured".into()));
        };
        if *waiting_for_keyframe {
            if !frame_dependency(frame.data, self.length_size)?.is_keyframe() {
                return Err(Error::DecoderNoOutputFrame);
            }
            *waiting_for_keyframe = false;
        }
        decoder.decode_frame_dyn(frame, callback)
    }
}

struct VideoToolbox {
    format: CFRetained<CMVideoFormatDescription>,
    session: CFRetained<VTDecompressionSession>,
    pixels: Vec<u8>,
}

type FrameOutput = Result<CFRetained<CVImageBuffer>, Error>;

impl VideoToolbox {
    fn new(configuration: &AvcConfiguration<'_>, require_hardware: bool) -> Result<Self, Error> {
        let mut pointers: Vec<_> = configuration
            .parameter_sets
            .iter()
            .map(|nalu| NonNull::from(&nalu[0]))
            .collect();
        let mut sizes: Vec<_> = configuration
            .parameter_sets
            .iter()
            .map(|set| set.len())
            .collect();
        let mut format = ptr::null();

        // SAFETY: Both arrays contain one entry for every validated parameter set.
        // Core Media consumes the arrays during the call and creates an owned format.
        let format = unsafe {
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                pointers.len(),
                NonNull::from(pointers.as_mut_slice()).cast(),
                NonNull::from(sizes.as_mut_slice()).cast(),
                configuration.length_size as i32,
                NonNull::from(&mut format),
            );
            retained_output("creating the H.264 format", status, format.cast_mut())?
        };

        // SAFETY: These are constant keys exported by the linked Apple frameworks.
        let decoder_specification = require_hardware.then(|| unsafe {
            CFDictionary::from_slices(
                &[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder],
                &[CFBoolean::new(true)],
            )
        });
        let pixel_format =
            CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        let image_attributes = CFDictionary::from_slices(
            &[unsafe { kCVPixelBufferPixelFormatTypeKey }],
            &[&*pixel_format],
        );
        let output_callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(decoded_frame),
            decompressionOutputRefCon: ptr::null_mut(),
        };
        let mut session = ptr::null_mut();

        // SAFETY: The format and dictionaries have the documented types. VideoToolbox
        // copies the callback record and returns an owned session.
        let session = unsafe {
            let status = VTDecompressionSession::create(
                None,
                &format,
                decoder_specification.as_ref().map(|dict| dict.as_ref()),
                Some(image_attributes.as_ref()),
                &output_callback,
                NonNull::from(&mut session),
            );
            retained_output("creating the VideoToolbox decoder", status, session)?
        };

        Ok(Self {
            format,
            session,
            pixels: Vec::new(),
        })
    }

    fn decode(&mut self, data: &[u8]) -> Result<DecodedFrame<'_>, Error> {
        if data.is_empty() {
            return Err(Error::DecoderNoOutputFrame);
        }
        let sample = self.make_sample(data)?;
        let mut output: FrameOutput = Err(Error::DecoderNoOutputFrame);

        // SAFETY: With both asynchronous and temporal processing flags clear,
        // VideoToolbox calls decoded_frame before returning, so output stays valid.
        let status = unsafe {
            self.session.decode_frame(
                &sample,
                VTDecodeFrameFlags::empty(),
                ptr::from_mut(&mut output).cast(),
                ptr::null_mut(),
            )
        };
        check_status("decoding H.264", status)?;

        let pixel_buffer = output?;
        copy_pixels(&pixel_buffer, &mut self.pixels)
    }

    fn make_sample(&self, data: &[u8]) -> Result<CFRetained<CMSampleBuffer>, Error> {
        let mut block = ptr::null_mut();
        let mut sample = ptr::null_mut();

        // SAFETY: Core Media owns the newly allocated data block and copies exactly
        // data.len() bytes from the input. The sample retains its block and format.
        unsafe {
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                data.len(),
                None,
                ptr::null(),
                0,
                data.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = retained_output("allocating the H.264 sample", status, block)?;
            check_status(
                "copying the H.264 sample",
                CMBlockBuffer::replace_data_bytes(
                    NonNull::from(data).cast(),
                    &block,
                    0,
                    data.len(),
                ),
            )?;
            let status = CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(&self.format),
                1,
                0,
                ptr::null(),
                1,
                &data.len(),
                NonNull::from(&mut sample),
            );
            retained_output("creating the H.264 sample", status, sample)
        }
    }
}

impl Drop for VideoToolbox {
    fn drop(&mut self) {
        // SAFETY: This decoder is the only owner of the session.
        unsafe { self.session.invalidate() };
    }
}

unsafe extern "C-unwind" fn decoded_frame(
    _: *mut c_void,
    output: *mut c_void,
    status: i32,
    _: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _: CMTime,
    _: CMTime,
) {
    let Some(output) = NonNull::new(output.cast::<FrameOutput>()) else {
        return;
    };
    // SAFETY: decode supplies a reference to the output slot. The pixel buffer is
    // borrowed from VideoToolbox, so retain it for use after this callback returns.
    unsafe {
        *output.as_ptr() =
            check_status("receiving the decoded H.264 frame", status).and_then(|()| {
                let image = NonNull::new(image).ok_or(Error::DecoderNoOutputFrame)?;
                Ok(CFRetained::retain(image))
            });
    }
}

fn check_status(operation: &str, status: i32) -> Result<(), Error> {
    if status == 0 {
        Ok(())
    } else {
        Err(Error::DecoderError(
            format!("Error {operation} (OSStatus {status})").into(),
        ))
    }
}

// SAFETY: A successful call must have returned a +1 reference of type T.
unsafe fn retained_output<T: Type>(
    operation: &str,
    status: i32,
    output: *mut T,
) -> Result<CFRetained<T>, Error> {
    check_status(operation, status)?;
    let output = NonNull::new(output).ok_or_else(|| {
        Error::DecoderError(format!("No object returned when {operation}").into())
    })?;
    Ok(unsafe { CFRetained::from_raw(output) })
}

fn copy_pixels<'a>(
    buffer: &CVPixelBuffer,
    pixels: &'a mut Vec<u8>,
) -> Result<DecodedFrame<'a>, Error> {
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        || CVPixelBufferGetPlaneCount(buffer) != 2
    {
        return Err(Error::DecoderError(
            "Unexpected VideoToolbox pixel format".into(),
        ));
    }

    let lock = LockedPixelBuffer::new(buffer)?;
    let width = CVPixelBufferGetWidth(buffer);
    let height = CVPixelBufferGetHeight(buffer);
    if width == 0 || height == 0 {
        return Err(Error::DecoderError(
            "Empty VideoToolbox pixel buffer".into(),
        ));
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);

    pixels.resize(BitmapFormat::Yuv420p.length_for_size(width, height), 0);
    let (y, chroma) = pixels.split_at_mut(width * height);
    let (u, v) = chroma.split_at_mut(chroma_width * chroma_height);
    for (dst, src) in y.chunks_exact_mut(width).zip(lock.rows(0, width, height)?) {
        dst.copy_from_slice(src);
    }
    for ((u, v), src) in u.iter_mut().zip(v).zip(
        lock.rows(1, chroma_width * 2, chroma_height)?
            .flat_map(|row| row.chunks_exact(2)),
    ) {
        *u = src[0];
        *v = src[1];
    }
    Ok(Bitmap::new(
        width as u32,
        height as u32,
        BitmapFormat::Yuv420p,
        pixels.as_slice(),
    ))
}

struct LockedPixelBuffer<'a>(&'a CVPixelBuffer);

impl<'a> LockedPixelBuffer<'a> {
    fn new(buffer: &'a CVPixelBuffer) -> Result<Self, Error> {
        // SAFETY: This takes a matched read-only lock for accessing the pixels.
        let status =
            unsafe { CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) };
        check_status("locking the decoded pixel buffer", status)?;
        Ok(Self(buffer))
    }

    fn rows(
        &self,
        plane: usize,
        row_bytes: usize,
        rows: usize,
    ) -> Result<impl Iterator<Item = &[u8]>, Error> {
        let stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, plane);
        let height = CVPixelBufferGetHeightOfPlane(self.0, plane);
        let base = CVPixelBufferGetBaseAddressOfPlane(self.0, plane);
        if base.is_null() || row_bytes == 0 || stride < row_bytes || rows == 0 || height < rows {
            return Err(Error::DecoderError(
                "Invalid VideoToolbox pixel plane".into(),
            ));
        }
        let length = stride
            .checked_mul(rows - 1)
            .and_then(|offset| offset.checked_add(row_bytes))
            .filter(|&length| length <= isize::MAX as usize)
            .ok_or_else(|| Error::DecoderError("VideoToolbox pixel plane is too large".into()))?;
        // SAFETY: The read-only lock keeps height rows of stride bytes accessible.
        // The iterator borrows the lock so no slice can outlive it.
        let data = unsafe { slice::from_raw_parts(base.cast::<u8>(), length) };
        Ok(data.chunks(stride).map(move |row| &row[..row_bytes]))
    }
}

impl Drop for LockedPixelBuffer<'_> {
    fn drop(&mut self) {
        // SAFETY: The lock was taken in new with the same flags.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, CVPixelBufferLockFlags::ReadOnly) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flv_rs::{FlvReader, Header, Tag, TagData, VideoPacket};
    use objc2_core_media::kCMVideoCodecType_H264;
    use objc2_video_toolbox::VTIsHardwareDecodeSupported;

    #[test]
    fn decodes_h264_from_flv() {
        let data = include_bytes!("../../../../tests/tests/swfs/visual/video/h264/hsv.flv");
        let mut reader = FlvReader::from_source(data);
        Header::parse(&mut reader).expect("FLV header");
        // SAFETY: H.264 is a valid codec identifier.
        let hardware = unsafe { VTIsHardwareDecodeSupported(kCMVideoCodecType_H264) };
        eprintln!("VideoToolbox H.264 hardware decode available: {hardware}");

        let mut decoder = None;
        let mut frames = 0;
        while let Ok(tag) = Tag::parse(&mut reader) {
            let TagData::Video(video) = tag.data else {
                continue;
            };
            match video.data {
                VideoPacket::AvcSequenceHeader(data) => {
                    let configuration = AvcConfiguration::parse(data).expect("AVC configuration");
                    decoder = Some(VideoToolbox::new(&configuration, hardware).expect("decoder"));
                    eprintln!("VideoToolbox H.264 session created");
                }
                VideoPacket::AvcNalu { data, .. } => {
                    match decoder.as_mut().expect("configured decoder").decode(data) {
                        Ok(frame) => {
                            assert_eq!((frame.width(), frame.height()), (256, 160));
                            assert_eq!(frame.into_buf().len(), 256 * 160 * 3 / 2);
                            frames += 1;
                        }
                        // A codec can accept a sample before producing a frame.
                        Err(Error::DecoderNoOutputFrame) => {}
                        Err(error) => panic!("{error}"),
                    }
                }
                _ => {}
            }
        }
        assert!(frames > 1, "expected a sequence of decoded frames");
        eprintln!("VideoToolbox decoded {frames} frames from the H.264 fixture");
    }
}
