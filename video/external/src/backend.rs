use crate::decoder::VideoDecoder;
#[cfg(feature = "openh264")]
use crate::decoder::openh264::OpenH264Codec;
#[cfg(all(feature = "openh264", target_os = "macos"))]
use crate::decoder::video_toolbox::{MacH264Decoder, OpenH264Fallback};
#[cfg(all(feature = "openh264", target_os = "macos"))]
use std::rc::Rc;

use ruffle_render::backend::RenderBackend;
use ruffle_render::bitmap::{BitmapInfo, PixelRegion};
use ruffle_video::VideoStreamHandle;
use ruffle_video::backend::VideoBackend;
use ruffle_video::error::Error;
use ruffle_video::frame::{EncodedFrame, FrameDependency};
use ruffle_video_software::backend::SoftwareVideoBackend;
use slotmap::SlotMap;

use swf::{VideoCodec, VideoDeblocking};

// Just to avoid the several conditional imports.
#[cfg(feature = "webcodecs")]
type LogSubscriberArc = std::sync::Arc<
    tracing_subscriber::layer::Layered<tracing_wasm::WASMLayer, tracing_subscriber::Registry>,
>;

enum ProxyOrStream {
    /// These streams are passed through to the wrapped software
    /// backend, accessed using the stored ("inner") handle,
    /// which is completely internal to this backend.
    Proxied(VideoStreamHandle),

    /// These streams are handled by this backend directly.
    Owned(VideoStream),
}

/// A video backend that falls back to the software backend for most codecs,
/// except for H.264, for which it uses an external decoder.
pub struct ExternalVideoBackend {
    streams: SlotMap<VideoStreamHandle, ProxyOrStream>,
    #[cfg(feature = "openh264")]
    openh264_codec: Option<OpenH264Codec>,
    #[cfg(all(feature = "openh264", target_os = "macos"))]
    video_toolbox: Option<VideoToolboxBackend>,
    // Needed for the callbacks in the `webcodecs` backend.
    #[cfg(feature = "webcodecs")]
    log_subscriber: Option<LogSubscriberArc>,
    software: SoftwareVideoBackend,
}

#[cfg(all(feature = "openh264", target_os = "macos"))]
struct VideoToolboxBackend {
    fallback: Option<Rc<OpenH264Fallback>>,
}

impl Default for ExternalVideoBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalVideoBackend {
    fn make_decoder(&self) -> Result<Box<dyn VideoDecoder>, Error> {
        #[cfg(all(feature = "openh264", target_os = "macos"))]
        if let Some(backend) = &self.video_toolbox {
            return Ok(Box::new(MacH264Decoder::new(backend.fallback.clone())));
        }

        #[cfg(feature = "openh264")]
        if let Some(h264_codec) = self.openh264_codec.as_ref() {
            let decoder = Box::new(crate::decoder::openh264::H264Decoder::new(h264_codec)?);
            return Ok(decoder);
        }

        #[cfg(feature = "webcodecs")]
        {
            let log_subscriber = self
                .log_subscriber
                .clone()
                .ok_or(Error::DecoderError("log subscriber not set".into()))?;
            let decoder = crate::decoder::webcodecs::H264Decoder::new(log_subscriber);
            return decoder.map(|decoder| Box::new(decoder) as Box<dyn VideoDecoder>);
        }

        #[allow(unreachable_code)]
        Err(Error::DecoderError("No H.264 decoder available".into()))
    }

    // Only the wrapped software backend will be available.
    pub fn new() -> Self {
        Self {
            streams: SlotMap::with_key(),
            #[cfg(feature = "openh264")]
            openh264_codec: None,
            #[cfg(all(feature = "openh264", target_os = "macos"))]
            video_toolbox: None,
            #[cfg(feature = "webcodecs")]
            log_subscriber: None,
            software: SoftwareVideoBackend::new(),
        }
    }

    #[cfg(feature = "openh264")]
    pub fn new_with_openh264(openh264_codec: OpenH264Codec) -> Self {
        Self {
            openh264_codec: Some(openh264_codec),
            ..Self::new()
        }
    }

    #[cfg(all(feature = "openh264", target_os = "macos"))]
    pub fn new_with_video_toolbox(
        fallback: Option<impl Fn() -> Result<OpenH264Codec, String> + 'static>,
    ) -> Self {
        Self {
            video_toolbox: Some(VideoToolboxBackend {
                fallback: fallback.map(|load| Rc::new(OpenH264Fallback::new(load))),
            }),
            ..Self::new()
        }
    }

    #[cfg(feature = "webcodecs")]
    pub fn new_with_webcodecs(log_subscriber: LogSubscriberArc) -> Self {
        Self {
            log_subscriber: Some(log_subscriber),
            ..Self::new()
        }
    }
}

// NOTE: The stream handles coming in through this API must not be
// conflated with the ones stored in `streams` as `Proxied`.
impl VideoBackend for ExternalVideoBackend {
    fn register_video_stream(
        &mut self,
        num_frames: u32,
        size: (u16, u16),
        codec: VideoCodec,
        filter: VideoDeblocking,
    ) -> Result<VideoStreamHandle, Error> {
        let proxy_or_stream = if codec == VideoCodec::H264 {
            let decoder = self.make_decoder()?;
            let stream = VideoStream::new(decoder);
            ProxyOrStream::Owned(stream)
        } else {
            ProxyOrStream::Proxied(
                self.software
                    .register_video_stream(num_frames, size, codec, filter)?,
            )
        };

        Ok(self.streams.insert(proxy_or_stream))
    }

    fn configure_video_stream_decoder(
        &mut self,
        stream: VideoStreamHandle,
        configuration_data: &[u8],
    ) -> Result<(), Error> {
        let stream = self
            .streams
            .get_mut(stream)
            .ok_or(Error::VideoStreamIsNotRegistered)?;

        match stream {
            ProxyOrStream::Proxied(handle) => self
                .software
                .configure_video_stream_decoder(*handle, configuration_data),
            ProxyOrStream::Owned(stream) => stream.decoder.configure_decoder(configuration_data),
        }
    }

    fn preload_video_stream_frame(
        &mut self,
        stream: VideoStreamHandle,
        encoded_frame: EncodedFrame<'_>,
    ) -> Result<FrameDependency, Error> {
        let stream = self
            .streams
            .get_mut(stream)
            .ok_or(Error::VideoStreamIsNotRegistered)?;

        match stream {
            ProxyOrStream::Proxied(handle) => self
                .software
                .preload_video_stream_frame(*handle, encoded_frame),
            ProxyOrStream::Owned(stream) => stream.decoder.preload_frame(encoded_frame),
        }
    }

    fn decode_video_stream_frame(
        &mut self,
        stream: VideoStreamHandle,
        encoded_frame: EncodedFrame<'_>,
        renderer: &mut dyn RenderBackend,
    ) -> Result<BitmapInfo, Error> {
        let stream = self
            .streams
            .get_mut(stream)
            .ok_or(Error::VideoStreamIsNotRegistered)?;

        match stream {
            ProxyOrStream::Proxied(handle) => {
                self.software
                    .decode_video_stream_frame(*handle, encoded_frame, renderer)
            }
            ProxyOrStream::Owned(stream) => stream.decoder.decode_frame(encoded_frame, |frame| {
                let width = frame.width();
                let height = frame.height();

                let handle = if let Some(bitmap) = &stream.bitmap
                    && (bitmap.width, bitmap.height) == (width, height)
                {
                    renderer.update_texture(
                        &bitmap.handle,
                        frame,
                        PixelRegion::for_whole_size(width, height),
                    )?;
                    bitmap.handle.clone()
                } else {
                    renderer.register_bitmap(frame)?
                };
                let bitmap = BitmapInfo {
                    handle,
                    width,
                    height,
                };
                stream.bitmap = Some(bitmap.clone());
                Ok(bitmap)
            }),
        }
    }
}

/// A single preloaded video stream.
pub struct VideoStream {
    bitmap: Option<BitmapInfo>,
    decoder: Box<dyn VideoDecoder>,
}

impl VideoStream {
    fn new(decoder: Box<dyn VideoDecoder>) -> Self {
        Self {
            decoder,
            bitmap: None,
        }
    }
}
