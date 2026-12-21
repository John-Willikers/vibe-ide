//! Which build of a program this is: crate version, CI build number and
//! commit, stamped in by the build scripts of vibe-gui and vibed
//! (`build-support/stamp.rs`). Use [`build_info!`](crate::build_info) in
//! the crate whose stamp you want.

/// Identity of one build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    /// Crate version, e.g. `0.1.0`.
    pub version: String,
    /// CI run number (`VIBE_BUILD`); `None` for local builds.
    pub build: Option<u64>,
    /// Commit sha (full in CI, from git locally); empty when unknown.
    pub commit: String,
    /// When the build script ran (unix seconds); `None` if unknown.
    pub built_at: Option<u64>,
}

impl BuildInfo {
    /// From the raw stamp values (see [`build_info!`](crate::build_info)).
    pub fn from_stamp(
        version: &str,
        build: Option<&str>,
        commit: Option<&str>,
        built_at: Option<&str>,
    ) -> Self {
        Self {
            version: version.to_string(),
            build: build.and_then(|b| b.trim().parse().ok()),
            commit: commit.unwrap_or_default().trim().to_string(),
            built_at: built_at.and_then(|t| t.trim().parse().ok()),
        }
    }

    /// The first 7 characters of the commit (may be empty).
    pub fn short_commit(&self) -> &str {
        short_sha(&self.commit)
    }

    /// `0.1.0 (build 57, a1b2c3d)`, `0.1.0 (dev, a1b2c3d)` or `0.1.0 (dev)`.
    pub fn display(&self) -> String {
        let mut parts = vec![match self.build {
            Some(b) => format!("build {b}"),
            None => "dev".to_string(),
        }];
        if !self.commit.is_empty() {
            parts.push(self.short_commit().to_string());
        }
        format!("{} ({})", self.version, parts.join(", "))
    }

    /// The version with the build as SemVer build metadata, as `vibed
    /// --version` prints it: `0.1.0+build.57.a1b2c3d` for a CI build, the
    /// plain `0.1.0` for a local one (so local builds print what they
    /// always did).
    pub fn semver(&self) -> String {
        match self.build {
            Some(b) if !self.commit.is_empty() => {
                format!("{}+build.{b}.{}", self.version, self.short_commit())
            }
            Some(b) => format!("{}+build.{b}", self.version),
            None => self.version.clone(),
        }
    }
}

/// The first 7 characters of a commit sha.
pub fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The [`BuildInfo`] of the crate this expands in.
#[macro_export]
macro_rules! build_info {
    () => {
        $crate::BuildInfo::from_stamp(
            env!("CARGO_PKG_VERSION"),
            option_env!("VIBE_BUILD_NUMBER"),
            option_env!("VIBE_BUILD_COMMIT"),
            option_env!("VIBE_BUILD_TIME"),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_ci_and_dev_builds() {
        let ci = BuildInfo::from_stamp(
            "0.1.0",
            Some("57"),
            Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"),
            Some("1766354400"),
        );
        assert_eq!(ci.build, Some(57));
        assert_eq!(ci.short_commit(), "a1b2c3d");
        assert_eq!(ci.display(), "0.1.0 (build 57, a1b2c3d)");
        assert_eq!(ci.semver(), "0.1.0+build.57.a1b2c3d");
        assert_eq!(ci.built_at, Some(1_766_354_400));

        let dev = BuildInfo::from_stamp("0.1.0", None, Some("abc1234"), None);
        assert_eq!(dev.display(), "0.1.0 (dev, abc1234)");
        assert_eq!(dev.semver(), "0.1.0");

        let bare = BuildInfo::from_stamp("0.1.0", Some("x"), None, Some("?"));
        assert_eq!((bare.build, bare.built_at), (None, None));
        assert_eq!(bare.display(), "0.1.0 (dev)");
        assert_eq!(
            BuildInfo::from_stamp("0.1.0", Some("9"), None, None).semver(),
            "0.1.0+build.9"
        );
    }
}
