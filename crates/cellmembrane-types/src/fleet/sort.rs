// SPDX-License-Identifier: AGPL-3.0-or-later

//! Fleet sort. The class and profile of one antibody.
//!
//! This is the ladder in `deploy/golgi/scripts/scan_sweep_sort.py`
//! (`fleet_sort`). The Python still reads the antibody file and writes
//! `fleet-sort.json`. The decision itself is here, and the branch order
//! is the law: the first match wins.

use serde::{Deserialize, Serialize};

use super::{DeceptionSignals, FleetAntibody};

/// The seven fleet classes. Commensal is self. Pathogen and parasite are non-self.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortClass {
    /// Keeps requesting after a rejection, or a large heavily masked fleet.
    Pathogen,
    /// Hides behind a stale Chrome, or rotates and ignores rejection.
    Parasite,
    /// Rotates identity without enough signal to call it a parasite.
    Stealth,
    /// Reads like a person or a development tool.
    Commensal,
    /// A proxy. Present, but the client behind it is not the requester.
    Ghost,
    /// Enough signal to keep, not enough to name.
    Partial,
    /// Too little to sort.
    Null,
}

/// The profile inside a class. The clean response is keyed by this name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetProfile {
    /// Came back after a hard rejection, more than five times.
    IgnoresRejection,
    /// Five or more deception marks and more than 5,000 matches.
    HeavyMaskingFleet,
    /// Hides, claims Chrome, and the Chrome version is stale.
    MaskingFleet,
    /// Rotates addresses and ignores rejection.
    RotatingIgnorer,
    /// Rotates, hides, and the confidence is below one half.
    StealthScraper,
    /// Claims Chrome, rotates, and does not walk pagination.
    RotatingImpersonator,
    /// Walks pages and mostly asks for commit URLs.
    CodeCrawler,
    /// Slow, and a real share of the requests are commit URLs.
    SlowReader,
    /// Brings a referrer and reads commits, from a stable address.
    DevReader,
    /// High confidence and at most two deception marks.
    HighConfClean,
    /// Poor headers, honest identity, mostly commit URLs.
    ProxyDev,
    /// No connection header, stable address, some commit URLs.
    ProxyReader,
    /// Almost every session is one page, and the match count is under ten.
    SingleProbe,
    /// Uniform encoding, under one hundred matches, stable address.
    UniformTool,
    /// Poor headers and some commit URLs, but not a proxy dev.
    UnclearReader,
    /// Two to four deception marks, confidence at least one half.
    MixedBehavior,
    /// Confidence at least one half, and no tighter profile matched.
    ModerateSignal,
    /// Nothing in the ladder matched.
    InsufficientSignal,
}

/// What the membrane does with a profile. Unknown profiles redirect softly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanAction {
    /// Send the requester to the clean page.
    RedirectClean,
    /// Let the requester through.
    AllowClean,
    /// A soft redirect. The default.
    SoftRedirect,
    /// A hard license wall.
    LicenseHard,
    /// Do not answer.
    Ignore,
}

/// One antibody, sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FleetSort {
    /// The class.
    pub class: SortClass,
    /// The profile inside that class.
    pub profile: FleetProfile,
    /// How many of the ten deception marks are set.
    ///
    /// `blame_ratio` is not one of the ten. The Python ladder does not count it.
    pub deception_score: u8,
}

/// How many of the ten ladder marks are set.
#[must_use]
pub const fn deception_score(signals: &DeceptionSignals) -> u8 {
    signals.hides_identity as u8
        + signals.rotates_ips as u8
        + signals.ignores_rejection as u8
        + signals.chrome_impersonation as u8
        + signals.stale_chrome as u8
        + signals.header_poverty as u8
        + signals.pagination_walk as u8
        + signals.connection_absent as u8
        + signals.encoding_uniform as u8
        + signals.accept_monoculture as u8
}

/// Sort one antibody. The first matching branch wins.
#[must_use]
pub fn classify_fleet(antibody: &FleetAntibody) -> FleetSort {
    let signals = &antibody.deception;
    let path = &antibody.path_pattern;
    let score = deception_score(signals);
    let commit = f64::from(path.commit_url_pct);
    let single_page = f64::from(path.single_page_pct);
    let has_referrer = f64::from(path.has_referrer_pct);
    let (class, profile) = sort_branch(
        signals,
        score,
        antibody.confidence,
        antibody.match_count,
        antibody.defection_count,
        antibody.timing.mean_interval_ms,
        commit,
        single_page,
        has_referrer,
    );
    FleetSort {
        class,
        profile,
        deception_score: score,
    }
}

/// The response for a profile.
#[must_use]
pub const fn clean_action(profile: FleetProfile) -> CleanAction {
    match profile {
        FleetProfile::CodeCrawler | FleetProfile::HighConfClean | FleetProfile::SlowReader => {
            CleanAction::AllowClean
        }
        FleetProfile::DevReader | FleetProfile::ProxyDev | FleetProfile::ProxyReader => {
            CleanAction::RedirectClean
        }
        FleetProfile::MixedBehavior
        | FleetProfile::ModerateSignal
        | FleetProfile::StealthScraper
        | FleetProfile::InsufficientSignal
        | FleetProfile::UnclearReader => CleanAction::SoftRedirect,
        FleetProfile::IgnoresRejection
        | FleetProfile::MaskingFleet
        | FleetProfile::RotatingImpersonator
        | FleetProfile::RotatingIgnorer
        | FleetProfile::HeavyMaskingFleet => CleanAction::LicenseHard,
        FleetProfile::SingleProbe | FleetProfile::UniformTool => CleanAction::Ignore,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
const fn sort_branch(
    signals: &DeceptionSignals,
    score: u8,
    confidence: f64,
    match_count: u64,
    defection_count: u32,
    mean_interval_ms: u32,
    commit_url_pct: f64,
    single_page_pct: f64,
    has_referrer_pct: f64,
) -> (SortClass, FleetProfile) {
    if signals.ignores_rejection && defection_count > 5 {
        (SortClass::Pathogen, FleetProfile::IgnoresRejection)
    } else if score >= 5 && match_count > 5_000 {
        (SortClass::Pathogen, FleetProfile::HeavyMaskingFleet)
    } else if signals.hides_identity && signals.chrome_impersonation && signals.stale_chrome {
        (SortClass::Parasite, FleetProfile::MaskingFleet)
    } else if signals.rotates_ips && signals.ignores_rejection {
        (SortClass::Parasite, FleetProfile::RotatingIgnorer)
    } else if signals.rotates_ips && signals.hides_identity && confidence < 0.5 {
        (SortClass::Stealth, FleetProfile::StealthScraper)
    } else if signals.chrome_impersonation && signals.rotates_ips && !signals.pagination_walk {
        (SortClass::Stealth, FleetProfile::RotatingImpersonator)
    } else if signals.pagination_walk && commit_url_pct > 0.7 {
        (SortClass::Commensal, FleetProfile::CodeCrawler)
    } else if mean_interval_ms > 5_000 && commit_url_pct > 0.3 && !signals.hides_identity {
        (SortClass::Commensal, FleetProfile::SlowReader)
    } else if has_referrer_pct > 0.3 && commit_url_pct > 0.5 && !signals.rotates_ips {
        (SortClass::Commensal, FleetProfile::DevReader)
    } else if confidence >= 0.7 && score <= 2 {
        (SortClass::Commensal, FleetProfile::HighConfClean)
    } else if signals.header_poverty && !signals.hides_identity && commit_url_pct > 0.5 {
        (SortClass::Ghost, FleetProfile::ProxyDev)
    } else if signals.connection_absent && !signals.rotates_ips && commit_url_pct > 0.3 {
        (SortClass::Ghost, FleetProfile::ProxyReader)
    } else if single_page_pct > 0.9 && match_count < 10 {
        (SortClass::Null, FleetProfile::SingleProbe)
    } else if signals.encoding_uniform && match_count < 100 && !signals.rotates_ips {
        (SortClass::Null, FleetProfile::UniformTool)
    } else if signals.header_poverty && commit_url_pct > 0.3 {
        (SortClass::Partial, FleetProfile::UnclearReader)
    } else if score >= 2 && score <= 4 && confidence >= 0.5 {
        (SortClass::Partial, FleetProfile::MixedBehavior)
    } else if confidence >= 0.5 {
        (SortClass::Partial, FleetProfile::ModerateSignal)
    } else {
        (SortClass::Null, FleetProfile::InsufficientSignal)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        DefensePosture, DeceptionSignals, FleetAntibody, PathPattern, TimingSignature,
        UaFingerprint, DEFAULT_FORGIVE_WINDOW_SECS,
    };
    use super::{CleanAction, FleetProfile, SortClass, classify_fleet, clean_action, deception_score};

    fn blank() -> FleetAntibody {
        FleetAntibody {
            id: "mark".to_owned(),
            ua_fingerprint: UaFingerprint {
                ua_count: 1,
                top_ua_pct: 1.0,
                platform_split: [0.0, 0.0, 1.0],
            },
            timing: TimingSignature {
                mean_interval_ms: 0,
                interval_cv: 1.0,
            },
            path_pattern: PathPattern {
                commit_url_pct: 0.0,
                single_page_pct: 0.0,
                has_referrer_pct: 0.0,
            },
            deception: DeceptionSignals::default(),
            confidence: 0.0,
            first_seen_epoch: 0,
            last_matched_epoch: 0,
            match_count: 0,
            escalation: DefensePosture::Observe,
            last_defection_epoch: 0,
            defection_count: 0,
            forgive_window_secs: DEFAULT_FORGIVE_WINDOW_SECS,
        }
    }

    fn expect(antibody: &FleetAntibody, class: SortClass, profile: FleetProfile, score: u8) {
        let sorted = classify_fleet(antibody);
        assert_eq!(sorted.class, class);
        assert_eq!(sorted.profile, profile);
        assert_eq!(sorted.deception_score, score);
    }

    #[test]
    fn every_branch_of_the_ladder() {
        let mut mark = blank();
        mark.deception.ignores_rejection = true;
        mark.defection_count = 6;
        expect(&mark, SortClass::Pathogen, FleetProfile::IgnoresRejection, 1);

        mark = blank();
        mark.deception.hides_identity = true;
        mark.deception.rotates_ips = true;
        mark.deception.ignores_rejection = true;
        mark.deception.chrome_impersonation = true;
        mark.deception.stale_chrome = true;
        mark.defection_count = 5;
        mark.match_count = 5_001;
        expect(
            &mark,
            SortClass::Pathogen,
            FleetProfile::HeavyMaskingFleet,
            5,
        );

        mark = blank();
        mark.deception.hides_identity = true;
        mark.deception.chrome_impersonation = true;
        mark.deception.stale_chrome = true;
        expect(&mark, SortClass::Parasite, FleetProfile::MaskingFleet, 3);

        mark = blank();
        mark.deception.rotates_ips = true;
        mark.deception.ignores_rejection = true;
        expect(&mark, SortClass::Parasite, FleetProfile::RotatingIgnorer, 2);

        mark = blank();
        mark.deception.rotates_ips = true;
        mark.deception.hides_identity = true;
        mark.confidence = 0.4;
        expect(&mark, SortClass::Stealth, FleetProfile::StealthScraper, 2);

        mark = blank();
        mark.deception.chrome_impersonation = true;
        mark.deception.rotates_ips = true;
        expect(
            &mark,
            SortClass::Stealth,
            FleetProfile::RotatingImpersonator,
            2,
        );

        mark = blank();
        mark.deception.pagination_walk = true;
        mark.path_pattern.commit_url_pct = 0.8;
        expect(&mark, SortClass::Commensal, FleetProfile::CodeCrawler, 1);

        mark = blank();
        mark.timing.mean_interval_ms = 5_001;
        mark.path_pattern.commit_url_pct = 0.4;
        expect(&mark, SortClass::Commensal, FleetProfile::SlowReader, 0);

        mark = blank();
        mark.path_pattern.has_referrer_pct = 0.4;
        mark.path_pattern.commit_url_pct = 0.6;
        expect(&mark, SortClass::Commensal, FleetProfile::DevReader, 0);

        mark = blank();
        mark.confidence = 0.7;
        expect(&mark, SortClass::Commensal, FleetProfile::HighConfClean, 0);

        mark = blank();
        mark.deception.header_poverty = true;
        mark.path_pattern.commit_url_pct = 0.6;
        mark.confidence = 0.6;
        expect(&mark, SortClass::Ghost, FleetProfile::ProxyDev, 1);

        mark = blank();
        mark.deception.connection_absent = true;
        mark.path_pattern.commit_url_pct = 0.4;
        expect(&mark, SortClass::Ghost, FleetProfile::ProxyReader, 1);

        mark = blank();
        mark.path_pattern.single_page_pct = 0.95;
        mark.match_count = 9;
        expect(&mark, SortClass::Null, FleetProfile::SingleProbe, 0);

        mark = blank();
        mark.deception.encoding_uniform = true;
        mark.match_count = 50;
        expect(&mark, SortClass::Null, FleetProfile::UniformTool, 1);

        mark = blank();
        mark.deception.hides_identity = true;
        mark.deception.header_poverty = true;
        mark.path_pattern.commit_url_pct = 0.4;
        mark.confidence = 0.4;
        mark.match_count = 100;
        expect(&mark, SortClass::Partial, FleetProfile::UnclearReader, 2);

        mark = blank();
        mark.deception.hides_identity = true;
        mark.deception.stale_chrome = true;
        mark.confidence = 0.5;
        mark.match_count = 200;
        expect(&mark, SortClass::Partial, FleetProfile::MixedBehavior, 2);

        mark = blank();
        mark.deception.ignores_rejection = true;
        mark.confidence = 0.5;
        mark.match_count = 200;
        expect(&mark, SortClass::Partial, FleetProfile::ModerateSignal, 1);

        mark = blank();
        mark.confidence = 0.4;
        expect(&mark, SortClass::Null, FleetProfile::InsufficientSignal, 0);
    }

    #[test]
    fn a_hard_rejection_outranks_a_heavy_mask() {
        let mut mark = blank();
        mark.deception = DeceptionSignals {
            hides_identity: true,
            rotates_ips: true,
            ignores_rejection: true,
            encoding_uniform: true,
            chrome_impersonation: true,
            header_poverty: true,
            stale_chrome: true,
            accept_monoculture: true,
            connection_absent: true,
            pagination_walk: true,
            ..DeceptionSignals::default()
        };
        mark.defection_count = 6;
        mark.match_count = 9_000;
        expect(
            &mark,
            SortClass::Pathogen,
            FleetProfile::IgnoresRejection,
            10,
        );
    }

    #[test]
    fn blame_ratio_is_not_a_ladder_mark() {
        let mut mark = blank();
        mark.deception.blame_ratio = true;
        assert_eq!(deception_score(&mark.deception), 0);
        expect(&mark, SortClass::Null, FleetProfile::InsufficientSignal, 0);
    }

    #[test]
    fn boundaries_that_do_not_cross() {
        let mut mark = blank();
        mark.defection_count = 5;
        mark.deception.ignores_rejection = true;
        mark.confidence = 0.4;
        expect(&mark, SortClass::Null, FleetProfile::InsufficientSignal, 1);

        mark = blank();
        mark.match_count = 5_000;
        mark.deception.hides_identity = true;
        mark.deception.rotates_ips = true;
        mark.deception.chrome_impersonation = true;
        mark.deception.stale_chrome = true;
        mark.deception.header_poverty = true;
        expect(&mark, SortClass::Parasite, FleetProfile::MaskingFleet, 5);

        mark = blank();
        mark.timing.mean_interval_ms = 5_000;
        mark.path_pattern.commit_url_pct = 0.4;
        expect(&mark, SortClass::Null, FleetProfile::InsufficientSignal, 0);

        mark = blank();
        mark.deception.pagination_walk = true;
        mark.path_pattern.commit_url_pct = 0.7;
        expect(&mark, SortClass::Null, FleetProfile::InsufficientSignal, 1);
    }

    #[test]
    fn each_profile_has_the_python_clean_response() {
        let rows = [
            (FleetProfile::DevReader, CleanAction::RedirectClean),
            (FleetProfile::CodeCrawler, CleanAction::AllowClean),
            (FleetProfile::ProxyDev, CleanAction::RedirectClean),
            (FleetProfile::ProxyReader, CleanAction::RedirectClean),
            (FleetProfile::HighConfClean, CleanAction::AllowClean),
            (FleetProfile::SlowReader, CleanAction::AllowClean),
            (FleetProfile::MixedBehavior, CleanAction::SoftRedirect),
            (FleetProfile::ModerateSignal, CleanAction::SoftRedirect),
            (FleetProfile::IgnoresRejection, CleanAction::LicenseHard),
            (FleetProfile::MaskingFleet, CleanAction::LicenseHard),
            (FleetProfile::RotatingImpersonator, CleanAction::LicenseHard),
            (FleetProfile::RotatingIgnorer, CleanAction::LicenseHard),
            (FleetProfile::HeavyMaskingFleet, CleanAction::LicenseHard),
            (FleetProfile::StealthScraper, CleanAction::SoftRedirect),
            (FleetProfile::InsufficientSignal, CleanAction::SoftRedirect),
            (FleetProfile::SingleProbe, CleanAction::Ignore),
            (FleetProfile::UniformTool, CleanAction::Ignore),
            (FleetProfile::UnclearReader, CleanAction::SoftRedirect),
        ];
        for (profile, action) in rows {
            assert_eq!(clean_action(profile), action);
        }
    }
}
