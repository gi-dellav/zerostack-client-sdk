//! System prompts shipped with zerostack.
//!
//! A system prompt is selected by ID, never by text: the ID names a Markdown
//! file whose contents become the system prompt for the run. [`SystemPrompt`]
//! covers every prompt that ships with zerostack and leaves
//! [`SystemPrompt::Generic`] for any other file, including user-defined
//! prompts.

use std::fmt;

/// ID of the system prompt to load for a run.
///
/// Pass this to [`Command::system_prompt`](crate::Command::system_prompt) or
/// [`Agent::with_system_prompt`](crate::agent::Agent::with_system_prompt). The variant
/// is only a typed spelling of the ID that zerostack receives (`code`, `ask`,
/// `plan`, and so on, or an arbitrary user prompt ID).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SystemPrompt {
    /// Answer questions in read-only mode (`ask.md`): cannot write, edit, or
    /// run bash.
    Ask,
    /// Help configure zerostack itself (`autoconfig.md`) by reading docs and
    /// editing the config file.
    Autoconfig,
    /// Explore ideas and think through problems (`brainstorm.md`) without
    /// writing code or committing to a design.
    Brainstorm,
    /// The default coding prompt (`code.md`): write, edit, and test code.
    Code,
    /// Find and fix root causes (`debug.md`) instead of treating symptoms.
    Debug,
    /// Adapt the workflow to the task (`default.md`), suggesting a more
    /// specialized prompt when one fits better.
    Default,
    /// Build distinctive frontend interfaces (`frontend-design.md`) with
    /// deliberate typography, layout, color, and motion.
    FrontendDesign,
    /// Coordinate a task across your own tools, read-only subagents, and
    /// headless `zerostack -p` subprocesses (`orchestrator.md`).
    Orchestrator,
    /// Produce a written plan and wait for approval (`plan.md`) without
    /// implementing it.
    Plan,
    /// Restructure code without changing behavior (`refactor.md`) to improve
    /// design and maintainability.
    Refactor,
    /// Review code for correctness, design, and testing (`review.md`) with
    /// actionable feedback.
    Review,
    /// Audit code for exploitable security vulnerabilities
    /// (`review-security.md`), reporting only high-confidence findings.
    ReviewSecurity,
    /// Refine code for clarity and consistency (`simplify.md`) while
    /// preserving behavior.
    Simplify,
    /// Teach a topic by asking questions (`tutor.md`), read-only and without
    /// lecturing.
    Tutor,
    /// Act as a proactive office assistant (`work.md`) for reports, workflows,
    /// and local document tasks.
    Work,
    /// Create or optimize agent prompts (`write-prompt.md`) and prompt
    /// templates.
    WritePrompt,
    /// Write unambiguous technical text (`write-text.md`) such as docs,
    /// instructions, and changelogs.
    WriteText,
    /// Any other prompt ID, resolved against the available prompt files.
    ///
    /// Use this for a user-defined prompt or for a shipped prompt added
    /// without a dedicated variant.
    Generic(String),
}

impl SystemPrompt {
    /// The prompt ID passed to zerostack.
    pub fn id(&self) -> &str {
        match self {
            SystemPrompt::Ask => "ask",
            SystemPrompt::Autoconfig => "autoconfig",
            SystemPrompt::Brainstorm => "brainstorm",
            SystemPrompt::Code => "code",
            SystemPrompt::Debug => "debug",
            SystemPrompt::Default => "default",
            SystemPrompt::FrontendDesign => "frontend-design",
            SystemPrompt::Orchestrator => "orchestrator",
            SystemPrompt::Plan => "plan",
            SystemPrompt::Refactor => "refactor",
            SystemPrompt::Review => "review",
            SystemPrompt::ReviewSecurity => "review-security",
            SystemPrompt::Simplify => "simplify",
            SystemPrompt::Tutor => "tutor",
            SystemPrompt::Work => "work",
            SystemPrompt::WritePrompt => "write-prompt",
            SystemPrompt::WriteText => "write-text",
            SystemPrompt::Generic(id) => id,
        }
    }

    /// Same as [`SystemPrompt::id`].
    pub fn as_str(&self) -> &str {
        self.id()
    }
}

impl fmt::Display for SystemPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl From<String> for SystemPrompt {
    fn from(id: String) -> Self {
        match id.as_str() {
            "ask" => SystemPrompt::Ask,
            "autoconfig" => SystemPrompt::Autoconfig,
            "brainstorm" => SystemPrompt::Brainstorm,
            "code" => SystemPrompt::Code,
            "debug" => SystemPrompt::Debug,
            "default" => SystemPrompt::Default,
            "frontend-design" => SystemPrompt::FrontendDesign,
            "orchestrator" => SystemPrompt::Orchestrator,
            "plan" => SystemPrompt::Plan,
            "refactor" => SystemPrompt::Refactor,
            "review" => SystemPrompt::Review,
            "review-security" => SystemPrompt::ReviewSecurity,
            "simplify" => SystemPrompt::Simplify,
            "tutor" => SystemPrompt::Tutor,
            "work" => SystemPrompt::Work,
            "write-prompt" => SystemPrompt::WritePrompt,
            "write-text" => SystemPrompt::WriteText,
            _ => SystemPrompt::Generic(id),
        }
    }
}

impl From<&str> for SystemPrompt {
    fn from(id: &str) -> Self {
        SystemPrompt::from(id.to_string())
    }
}

impl serde::Serialize for SystemPrompt {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.id())
    }
}

impl<'de> serde::Deserialize<'de> for SystemPrompt {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer).map(SystemPrompt::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_match_the_shipped_prompt_files() {
        assert_eq!(SystemPrompt::Code.id(), "code");
        assert_eq!(SystemPrompt::Ask.id(), "ask");
        assert_eq!(SystemPrompt::Plan.id(), "plan");
        assert_eq!(SystemPrompt::FrontendDesign.id(), "frontend-design");
        assert_eq!(SystemPrompt::ReviewSecurity.id(), "review-security");
        assert_eq!(SystemPrompt::WritePrompt.id(), "write-prompt");
        assert_eq!(SystemPrompt::Generic("mine".into()).id(), "mine");
    }

    #[test]
    fn parsing_recognizes_every_shipped_prompt() {
        for prompt in [
            SystemPrompt::Ask,
            SystemPrompt::Autoconfig,
            SystemPrompt::Brainstorm,
            SystemPrompt::Code,
            SystemPrompt::Debug,
            SystemPrompt::Default,
            SystemPrompt::FrontendDesign,
            SystemPrompt::Orchestrator,
            SystemPrompt::Plan,
            SystemPrompt::Refactor,
            SystemPrompt::Review,
            SystemPrompt::ReviewSecurity,
            SystemPrompt::Simplify,
            SystemPrompt::Tutor,
            SystemPrompt::Work,
            SystemPrompt::WritePrompt,
            SystemPrompt::WriteText,
        ] {
            assert_eq!(SystemPrompt::from(prompt.id()), prompt);
        }
        assert_eq!(
            SystemPrompt::from("mine"),
            SystemPrompt::Generic("mine".to_string())
        );
    }

    #[test]
    fn display_and_as_str_use_the_prompt_id() {
        assert_eq!(SystemPrompt::Plan.as_str(), "plan");
        assert_eq!(SystemPrompt::Generic("mine".into()).as_str(), "mine");
        assert_eq!(
            format!("{}", SystemPrompt::ReviewSecurity),
            "review-security"
        );
        assert_eq!(format!("{}", SystemPrompt::Generic("mine".into())), "mine");
    }

    #[test]
    fn serde_uses_the_prompt_id() {
        assert_eq!(
            serde_json::to_string(&SystemPrompt::Code).unwrap(),
            "\"code\""
        );
        assert_eq!(
            serde_json::from_str::<SystemPrompt>("\"plan\"").unwrap(),
            SystemPrompt::Plan
        );
        assert_eq!(
            serde_json::from_str::<SystemPrompt>("\"mine\"").unwrap(),
            SystemPrompt::Generic("mine".to_string())
        );
    }
}
