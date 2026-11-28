use ruffle_video::error::Error;
use ruffle_video::frame::FrameDependency;

pub(super) struct AvcConfiguration<'a> {
    pub length_size: usize,
    pub parameter_sets: Vec<&'a [u8]>,
}

impl<'a> AvcConfiguration<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, Error> {
        let Some(([1, profile, _, _, length_size, num_sps], mut data)) = data.split_first_chunk()
        else {
            return Err(Error::DecoderError(
                "Invalid AVC configuration header".into(),
            ));
        };

        let mut parameter_sets = Vec::new();
        let num_sps = num_sps & 0x1f;
        read_parameter_sets(&mut data, num_sps, 7, &mut parameter_sets)?;
        let num_pps = take(&mut data, 1)?[0];
        read_parameter_sets(&mut data, num_pps, 8, &mut parameter_sets)?;
        if num_sps == 0 || num_pps == 0 {
            return Err(Error::DecoderError("Missing AVC parameter sets".into()));
        }

        // High profiles can append chroma/bit-depth fields and SPS extensions.
        if matches!(profile, 100 | 110 | 122 | 144)
            && let Some(([chroma, luma, depth, num_ext], mut data)) = data.split_first_chunk()
            && chroma & 0xfc == 0xfc
            && luma & 0xf8 == 0xf8
            && depth & 0xf8 == 0xf8
        {
            read_parameter_sets(&mut data, *num_ext, 13, &mut parameter_sets)?;
        }

        Ok(Self {
            length_size: usize::from(length_size & 3) + 1,
            parameter_sets,
        })
    }
}

fn read_parameter_sets<'a>(
    data: &mut &'a [u8],
    count: u8,
    nal_type: u8,
    parameter_sets: &mut Vec<&'a [u8]>,
) -> Result<(), Error> {
    for _ in 0..count {
        let nalu = take_nalu(data, 2)?;
        if nalu[0] & 0x1f != nal_type {
            return Err(Error::DecoderError(
                "Unexpected AVC parameter set type".into(),
            ));
        }
        parameter_sets.push(nalu);
    }
    Ok(())
}

fn take<'a>(data: &mut &'a [u8], size: usize) -> Result<&'a [u8], Error> {
    let Some((prefix, rest)) = data.split_at_checked(size) else {
        return Err(Error::DecoderError("Truncated AVC data".into()));
    };
    *data = rest;
    Ok(prefix)
}

pub(super) fn take_nalu<'a>(data: &mut &'a [u8], length_size: usize) -> Result<&'a [u8], Error> {
    let length = take(data, length_size)?
        .iter()
        .fold(0, |length, &byte| (length << 8) | usize::from(byte));
    if length == 0 {
        return Err(Error::DecoderError("Empty AVC NAL unit".into()));
    }
    take(data, length)
}

pub(super) fn frame_dependency(
    mut data: &[u8],
    length_size: usize,
) -> Result<FrameDependency, Error> {
    while !data.is_empty() {
        // An IDR picture is independently decodable. AUD and SEI can precede it.
        if take_nalu(&mut data, length_size)?[0] & 0x1f == 5 {
            return Ok(FrameDependency::None);
        }
    }
    Ok(FrameDependency::Past)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_idr_after_an_access_unit_delimiter() {
        let data = [0, 1, 9, 0, 1, 5];
        assert!(
            frame_dependency(&data, 2)
                .expect("valid access unit")
                .is_keyframe()
        );
        assert!(frame_dependency(&data[..4], 2).is_err());
    }

    #[test]
    fn parses_parameter_sets_and_rejects_truncation() {
        let data = [1, 66, 0, 30, 255, 225, 0, 1, 103, 1, 0, 1, 104];
        let configuration = AvcConfiguration::parse(&data).expect("valid configuration");
        assert_eq!(configuration.length_size, 4);
        assert_eq!(configuration.parameter_sets, [&[103][..], &[104][..]]);
        for size in 0..data.len() {
            assert!(AvcConfiguration::parse(&data[..size]).is_err());
        }
    }
}
