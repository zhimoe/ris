use super::args::expand_placeholders;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillSource {
    Project,
    User,
    Extra,
}

impl SkillSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SkillSource::Project => "project",
            SkillSource::User => "user",
            SkillSource::Extra => "extra",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
    pub source: SkillSource,
    pub disable_model_invocation: bool,
    pub allowed_tools: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct SkillExpansion {
    pub skill: Skill,
    pub content: String,
    pub resources: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
}

impl SkillRegistry {
    /// Discover skills. Precedence: project dirs → user dirs → extra dirs; the
    /// first skill with a given name wins.
    pub fn discover(workspace: &Path, home: Option<&Path>, extra_dirs: &[PathBuf]) -> Self {
        let mut roots: Vec<(PathBuf, SkillSource)> = Vec::new();
        for rel in [".ris/skills", ".agents/skills"] {
            roots.push((workspace.join(rel), SkillSource::Project));
        }
        if let Some(home) = home {
            for rel in [".ris/skills", ".agents/skills"] {
                roots.push((home.join(rel), SkillSource::User));
            }
        }
        for dir in extra_dirs {
            roots.push((dir.clone(), SkillSource::Extra));
        }
        Self::from_roots(&roots)
    }

    pub fn from_roots(roots: &[(PathBuf, SkillSource)]) -> Self {
        let mut skills: Vec<Skill> = Vec::new();
        for (root, source) in roots {
            for file in find_skill_files(root) {
                if let Some(skill) = parse_skill_file(&file, *source) {
                    if skills
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(&skill.name))
                    {
                        continue;
                    }
                    skills.push(skill);
                }
            }
        }
        Self { skills }
    }

    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name).or_else(|| {
            self.skills
                .iter()
                .find(|s| s.name.eq_ignore_ascii_case(name))
        })
    }

    /// Catalog injected into the system prompt: name, description and path only.
    pub fn catalog_prompt(&self) -> String {
        let visible: Vec<&Skill> = self
            .skills
            .iter()
            .filter(|s| !s.disable_model_invocation)
            .collect();
        if visible.is_empty() {
            return String::new();
        }
        let mut s = String::from(
            "Skills are instruction packages. When a task matches a skill, call the `use_skill` tool with its name (and optional args) to load its full instructions before acting.\n\n",
        );
        for skill in visible {
            s.push_str(&format!(
                "- `{}`: {} (path: {})\n",
                skill.name,
                skill.description,
                skill.path.display()
            ));
        }
        s
    }

    pub fn expand(&self, name: &str, args: &str) -> Result<SkillExpansion, String> {
        let skill = self
            .get(name)
            .ok_or_else(|| format!("unknown skill `{name}`"))?
            .clone();
        let content = expand_placeholders(&skill.body, args);
        let resources = list_resources(&skill.path);
        Ok(SkillExpansion {
            skill,
            content,
            resources,
        })
    }
}

fn find_skill_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return out;
    }
    let direct = root.join("SKILL.md");
    if direct.is_file() {
        out.push(direct);
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !is_hidden(p))
            .collect();
        names.sort();
        for sub in names.into_iter().rev() {
            let skill_md = sub.join("SKILL.md");
            if skill_md.is_file() {
                out.push(skill_md);
            } else {
                stack.push((sub, depth + 1));
            }
        }
    }
    out.sort();
    out
}

fn is_hidden(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with('.') && n != ".ris" && n != ".agents")
        .unwrap_or(false)
}

/// Parse a `SKILL.md` file. Returns `None` if it cannot be read or has no usable body.
pub fn parse_skill_file(path: &Path, source: SkillSource) -> Option<Skill> {
    let text = fs::read_to_string(path).ok()?;
    let (front, body) = split_frontmatter(&text);
    let mut meta = parse_simple_yaml(front);
    let dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = meta
        .remove("name")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(dir_name);
    let body_trimmed = body.trim();
    let description = meta
        .remove("description")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            body_trimmed
                .lines()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.trim().chars().take(160).collect())
                .unwrap_or_default()
        });
    let disable = meta
        .get("disable-model-invocation")
        .or_else(|| meta.get("disable_model_invocation"))
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
        .unwrap_or(false);
    let allowed_tools = meta
        .get("allowed-tools")
        .or_else(|| meta.get("allowed_tools"))
        .map(|v| {
            v.trim_start_matches('[')
                .trim_end_matches(']')
                .split(',')
                .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        });
    Some(Skill {
        name,
        description,
        body: body_trimmed.to_string(),
        path: path.to_path_buf(),
        source,
        disable_model_invocation: disable,
        allowed_tools,
    })
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(rest) = stripped
        .strip_prefix("---\n")
        .or_else(|| stripped.strip_prefix("---\r\n"))
    {
        let mut idx = 0usize;
        for line in rest.split_inclusive('\n') {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed == "---" || trimmed == "..." {
                let front = &rest[..idx];
                let body = &rest[idx + line.len()..];
                return (Some(front), body);
            }
            idx += line.len();
        }
    }
    (None, stripped)
}

/// Minimal YAML frontmatter parser: `key: value`, quoted scalars, inline
/// lists and `- item` blocks. Nested maps are ignored.
fn parse_simple_yaml(front: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let Some(front) = front else { return map };
    let mut current_list_key: Option<String> = None;
    for raw in front.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            if let Some(key) = &current_list_key {
                let entry = map.entry(key.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(',');
                }
                entry.push_str(&unquote(rest.trim()));
            }
            continue;
        }
        current_list_key = None;
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if value.is_empty() {
                current_list_key = Some(key.clone());
                map.entry(key).or_default();
            } else {
                map.insert(key, unquote(value));
            }
        }
    }
    map
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn list_resources(skill_md: &Path) -> Vec<String> {
    let Some(dir) = skill_md.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) != Some("SKILL.md")
                && let Ok(rel) = p.strip_prefix(dir)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out.truncate(100);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn discovers_project_and_user_skills_with_precedence() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write(
            &ws.path().join(".ris/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Project deploy steps\nallowed-tools: [shell, read]\n---\nDeploy with $ARGUMENTS to $env. See scripts/run.sh.",
        );
        write(
            &ws.path()
                .join(".agents/skills/nested/group/review/SKILL.md"),
            "---\nname: review\ndescription: Code review\n---\nReview it.\n",
        );
        write(
            &home.path().join(".ris/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: User deploy (shadowed)\n---\nuser body",
        );
        write(
            &home.path().join(".ris/skills/hidden/SKILL.md"),
            "---\nname: hidden\ndescription: Not auto\n---\nSecret.",
        );
        let reg = SkillRegistry::discover(ws.path(), Some(home.path()), &[]);
        assert_eq!(reg.skills().len(), 3);
        let deploy = reg.get("deploy").unwrap();
        assert_eq!(deploy.description, "Project deploy steps");
        assert_eq!(deploy.source, SkillSource::Project);
        assert_eq!(
            deploy.allowed_tools.as_ref().unwrap(),
            &vec!["shell".to_string(), "read".to_string()]
        );
        assert!(reg.get("review").is_some());
        let catalog = reg.catalog_prompt();
        assert!(catalog.contains("`deploy`"));
        assert!(!catalog.contains("Deploy with"));
    }

    #[test]
    fn expands_arguments_and_lists_resources() {
        let ws = tempfile::tempdir().unwrap();
        write(
            &ws.path().join(".ris/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Deploy\n---\nDeploy to $1 in $env with $ARGUMENTS.",
        );
        write(
            &ws.path().join(".ris/skills/deploy/scripts/run.sh"),
            "echo hi",
        );
        let reg = SkillRegistry::discover(ws.path(), None, &[]);
        let exp = reg.expand("deploy", "prod env=eu-west").unwrap();
        assert_eq!(
            exp.content,
            "Deploy to prod in eu-west with prod env=eu-west."
        );
        assert_eq!(exp.resources, vec!["scripts/run.sh".to_string()]);
        assert!(reg.expand("missing", "").is_err());
    }
}
