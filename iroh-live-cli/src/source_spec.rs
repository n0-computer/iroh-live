//! The `--video` and `--audio` source specifiers.
//!
//! The grammar lives in `moq_ext_sources::spec`, with its parser and the
//! opener of the plain sources. Both specifiers implement `FromStr`, so clap
//! rejects a bad one while it parses the arguments, and a config file while it
//! loads. [`SourceArg`] adds `none`, which the flags take for no source.

use std::{fmt, str::FromStr};

use iroh_live::media::spec::ParseSpecError;
#[cfg(all(target_os = "linux", feature = "rpicam"))]
pub(crate) use iroh_live::media::spec::RpicamMode;
pub(crate) use iroh_live::media::spec::{
    AudioSourceSpec, OpenOptions, TestPattern, TestTone, VideoSourceSpec,
};
use serde::Deserialize;

/// A `--video` or `--audio` value: a source specifier, or `none` for no source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceArg<S> {
    /// The source a specifier names.
    Source(S),
    /// No source.
    None,
}

impl<S> SourceArg<S> {
    /// Returns the specifier, or `None` for `none`.
    pub(crate) fn spec(&self) -> Option<&S> {
        match self {
            Self::Source(spec) => Some(spec),
            Self::None => None,
        }
    }
}

impl<S: FromStr<Err = ParseSpecError>> FromStr for SourceArg<S> {
    type Err = ParseSpecError;

    /// Parses `none`, or else a specifier.
    fn from_str(text: &str) -> Result<Self, ParseSpecError> {
        if text.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        text.parse().map(Self::Source)
    }
}

impl<S: fmt::Display> fmt::Display for SourceArg<S> {
    /// Writes the value in the form [`FromStr`] reads.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(spec) => spec.fmt(f),
            Self::None => f.write_str("none"),
        }
    }
}

impl<'de, S: FromStr<Err = ParseSpecError>> Deserialize<'de> for SourceArg<S> {
    /// Reads the value from the string [`FromStr`] parses.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl<S> From<S> for SourceArg<S> {
    fn from(spec: S) -> Self {
        Self::Source(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `none` is no source, in any case, and anything else a specifier.
    #[test]
    fn none_is_no_source() {
        for none in ["none", "NONE"] {
            let video: SourceArg<VideoSourceSpec> = none.parse().expect("none");
            assert_eq!(video, SourceArg::None);
            assert_eq!(video.to_string(), "none");
        }
        let audio: SourceArg<AudioSourceSpec> = "mic".parse().expect("a microphone");
        assert_eq!(audio.spec(), Some(&AudioSourceSpec::Microphone(None)));
        assert!("webcam".parse::<SourceArg<VideoSourceSpec>>().is_err());
    }
}
