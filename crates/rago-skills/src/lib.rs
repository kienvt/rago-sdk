#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod parser;
pub mod registry;
pub mod tools;

pub use parser::{ParsedSkill, SkillFrontmatter, parse_skill_dir, parse_skill_markdown};
pub use registry::{RegisteredSkill, SkillNamespace, SkillPin, SkillRegistry};
pub use tools::{LoadSkillTool, ReadSkillResourceTool, skill_meta_tools};
