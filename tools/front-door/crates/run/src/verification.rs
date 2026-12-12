//! Advisory build guidance for writer lanes.
use provenant_records::run::HarnessProfile;

const KNOB: &str = "lanes.builds";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationResolution {
    policy: &'static str,
    source: &'static str,
}

impl VerificationResolution {
    pub fn resolve(profile: &HarnessProfile, _brief: &str) -> Self {
        let policy = match profile.knobs.get(KNOB).and_then(|value| value.as_str()) {
            Some("allowed") => "allowed",
            Some("off") => "off",
            _ => "targeted",
        };
        let source = if profile.knobs.contains_key(KNOB) {
            provenant_config::knob_source(profile, KNOB).as_str()
        } else {
            "default"
        };
        Self { policy, source }
    }

    pub fn paragraph(&self) -> String {
        let guidance = match self.policy {
            "allowed" => {
                "Run the checks and generators your change needs, including builds and tests."
            }
            "off" => "Format your changes; leave builds and tests to the chair and CI.",
            _ => {
                "Run the checks and generators your change needs, including targeted builds and tests."
            }
        };
        format!(
            "Verification: {guidance} (source: {}; {KNOB}={}).\n",
            self.source, self.policy
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_policy_guides_lane_checks() {
        let mut profile = HarnessProfile::default();
        assert!(
            VerificationResolution::resolve(&profile, "")
                .paragraph()
                .contains("targeted builds and tests")
        );
        profile.knobs.insert(KNOB.into(), "off".into());
        assert!(
            VerificationResolution::resolve(&profile, "")
                .paragraph()
                .contains("leave builds and tests")
        );
        profile.knobs.insert(KNOB.into(), "allowed".into());
        assert!(
            VerificationResolution::resolve(&profile, "")
                .paragraph()
                .contains("including builds and tests")
        );
    }
}
