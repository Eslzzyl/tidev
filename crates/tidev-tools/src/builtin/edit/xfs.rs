//! Minimal filesystem types for [`path_policy`] and the ast tests, replacing
//! `omp-xfs`.

/// File kind reported to glob recovery matching and walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    File,
    Dir,
    Symlink,
}

/// Filesystem handle; [`Fs::native`] is the only flavor tidev uses.
#[derive(Debug, Default)]
pub struct Fs;

impl Fs {
    /// The native filesystem handle.
    pub fn native() -> Self {
        Self
    }
}

/// Glob patterns, mirroring `omp_xfs::pattern`.
pub mod pattern {
    use globset::{Error as GlobsetError, Glob as GlobsetGlob, GlobBuilder};

    /// Compiled glob wrapper matching on the base name, as `omp-xfs` did.
    #[derive(Debug, Clone)]
    pub struct Glob(GlobsetGlob);

    impl Glob {
        /// Compile `pattern`, mirroring `omp_xfs::pattern::Glob::new`.
        pub fn new(pattern: &str) -> Result<Self, GlobsetError> {
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map(Self)
        }

        /// Whether `name` (the base component) matches the pattern.
        pub fn is_match_base(&self, _path: &[u8], name: &[u8]) -> bool {
            let decoded = String::from_utf8_lossy(name);
            self.0
                .compile_matcher()
                .is_match(std::path::Path::new(&*decoded))
        }
    }
}

/// Repository walking, mirroring the `omp_xfs::walk` surface the ast tests use.
pub mod walk {
    use std::path::{Path, PathBuf};

    use super::{FileType, Fs};

    /// Walk options honored by [`collect`].
    #[derive(Debug, Clone)]
    pub struct Options {
        /// Honor `.gitignore` files.
        pub gitignore: bool,
        /// Skip entries inside `.git`.
        pub skip_git: bool,
    }

    impl Default for Options {
        fn default() -> Self {
            Self {
                gitignore: true,
                skip_git: true,
            }
        }
    }

    /// Per-entry walk decision.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Action {
        /// Keep the entry and descend.
        Continue,
        /// Drop the entry (and its subtree for directories).
        Skip,
    }

    /// One walked entry, relative to the walk root.
    #[derive(Debug, Clone)]
    pub struct Entry {
        /// Whether the entry is a file, directory, or symlink.
        pub file_type: FileType,
        /// The entry path relative to the walk root.
        pub rel: PathBuf,
    }

    impl Entry {
        /// The entry path relative to the walk root.
        pub fn rel_path(&self) -> &Path {
            &self.rel
        }
    }

    /// Walk `root`, keeping entries the visitor accepts.
    pub async fn collect(
        fs: &Fs,
        root: &Path,
        opts: &Options,
        _nested: bool,
        mut visit: impl FnMut(&Fs, &Entry) -> Action,
    ) -> Result<Vec<Entry>, std::io::Error> {
        let _ = fs;
        let mut builder = ignore::WalkBuilder::new(root);
        builder.git_ignore(opts.gitignore);
        builder.require_git(!opts.skip_git);
        let mut out = Vec::new();
        for result in builder.build() {
            let Ok(entry) = result else { continue };
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(path).to_path_buf();
            let file_type = if entry.file_type().is_some_and(|t| t.is_dir()) {
                FileType::Dir
            } else if entry.file_type().is_some_and(|t| t.is_symlink()) {
                FileType::Symlink
            } else {
                FileType::File
            };
            if visit(fs, &Entry { file_type, rel }) == Action::Continue {
                let path = path.to_path_buf();
                let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                let file_type = if path.is_dir() {
                    FileType::Dir
                } else if path.is_symlink() {
                    FileType::Symlink
                } else {
                    FileType::File
                };
                out.push(Entry { file_type, rel });
            }
        }
        Ok(out)
    }
}
