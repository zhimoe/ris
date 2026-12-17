//! Progressive-disclosure skills (`SKILL.md`), project instructions and
//! argument expansion. Filesystem-only; no runtime or UI knowledge.

mod args;
mod instructions;
mod skills;

pub use args::split_args;
pub use instructions::{InstructionFile, assemble_instructions, discover_instructions};
pub use skills::{Skill, SkillExpansion, SkillRegistry, SkillSource, parse_skill_file};
