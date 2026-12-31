// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! How many files this process may open at once. Every connection takes one,
//! and so does every file the share store keeps open.

use std::io;

/// How many files a node asks for when it starts, as its systemd units and
/// compose files do. The system often allows far more (Docker 524,288), but
/// the default limit for miners follows this number, and each miner costs
/// memory too.
pub const OPEN_FILES: u64 = 65_536;

/// Let this process open [`OPEN_FILES`] files, or as many as the system lets
/// it, and return how many that is. A higher limit stays as it is.
///
/// A shell or a plain `docker run` starts a program with 1,024 and leaves it
/// to the program to ask for more.
pub fn raise_open_file_limit() -> io::Result<u64> {
    rlimit::increase_nofile_limit(OPEN_FILES)
}

/// How many files this process may open now, or `None` where the system has
/// no such limit (Windows) or does not tell.
pub fn open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    let limit = rlimit::getrlimit(rlimit::Resource::NOFILE)
        .ok()
        .map(|(soft_limit, _hard_limit)| soft_limit);
    #[cfg(not(unix))]
    let limit = None;
    limit
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rlimit::{Resource, getrlimit, setrlimit};

    /// The limits belong to the whole process, so the cases share one test.
    #[test]
    fn the_limit_is_raised_as_far_as_the_system_allows_and_never_lowered() {
        let (_, hard_limit) = getrlimit(Resource::NOFILE).unwrap();
        setrlimit(Resource::NOFILE, 1_024, hard_limit).unwrap();
        assert_eq!(open_file_limit(), Some(1_024));
        assert_eq!(raise_open_file_limit().unwrap(), OPEN_FILES.min(hard_limit));
        assert_eq!(open_file_limit(), Some(OPEN_FILES.min(hard_limit)));

        //* A limit that is high already stays.
        setrlimit(Resource::NOFILE, hard_limit, hard_limit).unwrap();
        assert_eq!(raise_open_file_limit().unwrap(), hard_limit);
        assert_eq!(open_file_limit(), Some(hard_limit));

        //* A system that allows one file less gives what it has.
        let fewer_files = hard_limit.min(OPEN_FILES - 1);
        setrlimit(Resource::NOFILE, 1_024, fewer_files).unwrap();
        assert_eq!(raise_open_file_limit().unwrap(), fewer_files);
        assert_eq!(open_file_limit(), Some(fewer_files));
    }
}
