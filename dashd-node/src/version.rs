//! Which build this is: the version, with the label and the commit the release script passes in.
//!
//! `contrib/node/release/build.sh` compiles with `RDASHD_BUILD_LABEL` (`release` or `rc.<n>`) and
//! `RDASHD_BUILD_COMMIT` (40 lowercase hex digits). Any other build has neither. One without the
//! other, or a value of another form, does not compile.

const BUILD: Build =
    match Build::new(option_env!("RDASHD_BUILD_LABEL"), option_env!("RDASHD_BUILD_COMMIT")) {
        Ok(build) => build,
        Err(why) => panic!("{}", why),
    };
const BYTES: [u8; length(&BUILD.version)] = join(&BUILD.version);

/// Core's `FormatFullVersion()` for this build: `v1.2.3-rc.1+<commit>`, `v1.2.3+release.<commit>`
/// or, without a label, `v1.2.3`.
pub const FULL_VERSION: &str = match std::str::from_utf8(&BYTES) {
    Ok(version) => version,
    Err(_) => panic!("the version is not UTF-8"),
};

/// What kind of build this is.
pub const KIND: Kind = BUILD.kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Release,
    /// A build for testing before a release. Core warns in such a build of its own.
    PreRelease,
    /// No release: a build for ourselves. It reports what its Dash Core pin, built as a release,
    /// reports: no pre-release warning.
    Unlabelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Build {
    kind: Kind,
    /// The parts of [`FULL_VERSION`].
    version: [&'static str; 5],
}

impl Build {
    const fn new(
        label: Option<&'static str>,
        commit: Option<&'static str>,
    ) -> Result<Build, &'static str> {
        const BASE: &str = concat!("v", env!("CARGO_PKG_VERSION"));
        let (label, commit) = match (label, commit) {
            (Some(label), Some(commit)) => (label, commit),
            (None, None) => {
                let version = [BASE, "", "", "", ""];
                return Ok(Build {
                    kind: Kind::Unlabelled,
                    version,
                });
            }
            _ => return Err("set both RDASHD_BUILD_LABEL and RDASHD_BUILD_COMMIT, or neither"),
        };
        if !is_commit(commit.as_bytes()) {
            return Err("RDASHD_BUILD_COMMIT is not 40 lowercase hex digits");
        }
        let commit = commit.split_at(12).0;
        match label.as_bytes() {
            b"release" => Ok(Build {
                kind: Kind::Release,
                version: [BASE, "+", label, ".", commit],
            }),
            [b'r', b'c', b'.', b'1'..=b'9', rest @ ..] if all_digits(rest) => Ok(Build {
                kind: Kind::PreRelease,
                version: [BASE, "-", label, "+", commit],
            }),
            _ => Err("RDASHD_BUILD_LABEL is neither `release` nor `rc.<n>`"),
        }
    }
}

const fn is_commit(mut bytes: &[u8]) -> bool {
    if bytes.len() != 40 {
        return false;
    }
    while let [b'0'..=b'9' | b'a'..=b'f', rest @ ..] = bytes {
        bytes = rest;
    }
    bytes.is_empty()
}

const fn all_digits(mut bytes: &[u8]) -> bool {
    while let [b'0'..=b'9', rest @ ..] = bytes {
        bytes = rest;
    }
    bytes.is_empty()
}

const fn length(parts: &[&str; 5]) -> usize {
    parts[0].len() + parts[1].len() + parts[2].len() + parts[3].len() + parts[4].len()
}

const fn join<const N: usize>(parts: &[&str; 5]) -> [u8; N] {
    let mut out = [0; N];
    let (mut part, mut at) = (0, 0);
    while part < parts.len() {
        let bytes = parts[part].as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            out[at] = bytes[i];
            (i, at) = (i + 1, at + 1);
        }
        part += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "24add55cc8f27493265be4581ccdaacfaaa76cd5";
    const V: &str = env!("CARGO_PKG_VERSION");

    fn made(label: Option<&'static str>, commit: Option<&'static str>) -> Option<(Kind, String)> {
        Build::new(label, commit).ok().map(|b| (b.kind, b.version.concat()))
    }

    #[test]
    fn a_labelled_build_names_its_label_and_commit() {
        for label in ["rc.1", "rc.20"] {
            let version = format!("v{V}-{label}+24add55cc8f2");
            assert_eq!(made(Some(label), Some(COMMIT)), Some((Kind::PreRelease, version)));
        }
        let version = format!("v{V}+release.24add55cc8f2");
        assert_eq!(made(Some("release"), Some(COMMIT)), Some((Kind::Release, version)));
        assert_eq!(made(None, None), Some((Kind::Unlabelled, format!("v{V}"))));
    }

    #[test]
    fn a_malformed_label_or_commit_is_refused() {
        for label in
            ["", "rc", "rc.", "rc.0", "rc.01", "rc.1a", "rc1", "Release", "release ", "beta.1"]
        {
            assert_eq!(made(Some(label), Some(COMMIT)), None, "{label:?}");
        }
        let long: &'static str = "24add55cc8f27493265be4581ccdaacfaaa76cd50";
        let upper: &'static str = "24ADD55CC8F27493265BE4581CCDAACFAAA76CD5";
        for commit in ["", &COMMIT[..12], &COMMIT[..39], long, upper] {
            assert_eq!(made(Some("rc.1"), Some(commit)), None, "{commit:?}");
        }
        assert_eq!(made(Some("rc.1"), None), None);
        assert_eq!(made(None, Some(COMMIT)), None);
    }

    /// The constants are this build's, whichever it is.
    #[test]
    fn the_constants_join_the_parts() {
        assert_eq!(FULL_VERSION, BUILD.version.concat());
        assert!(FULL_VERSION.starts_with(&format!("v{V}")), "{FULL_VERSION}");
    }
}
