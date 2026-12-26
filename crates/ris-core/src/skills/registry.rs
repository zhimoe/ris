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
        for rel in [
            ".ris/skills",
            ".agents/skills",
            ".claude/skills",
            ".codex/skills",
        ] {
            roots.push((workspace.join(rel), SkillSource::Project));
        }
        if let Some(home) = home {
            for rel in [
                ".ris/skills",
                ".agents/skills",
                ".claude/skills",
                ".codex/skills",
            ] {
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
            .filter(|p| !p.is_symlink() && p.is_dir() && !is_hidden(p))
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
    let mut meta = parse_frontmatter(front)?;
    let dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = meta
        .scalars
        .remove("name")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(dir_name);
    let body_trimmed = body.trim();
    let description = meta
        .scalars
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
        .scalars
        .get("disable-model-invocation")
        .or_else(|| meta.scalars.get("disable_model_invocation"))
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
        .unwrap_or(false);
    let allowed_tools = meta
        .lists
        .remove("allowed-tools")
        .or_else(|| meta.lists.remove("allowed_tools"))
        .or_else(|| {
            meta.scalars
                .get("allowed-tools")
                .or_else(|| meta.scalars.get("allowed_tools"))
                .map(|v| split_allowed_tools(v))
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

#[derive(Default)]
struct FrontmatterFields {
    scalars: std::collections::HashMap<String, String>,
    lists: std::collections::HashMap<String, Vec<String>>,
}

/// Split a scalar `allowed-tools` value on commas or whitespace while keeping
/// parenthesized tool specs like `Bash(git status)` intact.
fn split_allowed_tools(raw: &str) -> Vec<String> {
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut paren_depth = 0usize;
    let mut quote: Option<char> = None;
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        let item = cur.trim().trim_matches('"').trim_matches('\'').trim();
        if !item.is_empty() {
            out.push(item.to_string());
        }
        cur.clear();
    };
    for ch in trimmed.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => {
                paren_depth += 1;
                cur.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' | ' ' | '\t' | '\n' if paren_depth == 0 => flush(&mut cur, &mut out),
            _ => cur.push(ch),
        }
    }
    flush(&mut cur, &mut out);
    out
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

fn parse_frontmatter(front: Option<&str>) -> Option<FrontmatterFields> {
    let mut fields = FrontmatterFields::default();
    let Some(front) = front.filter(|s| !s.trim().is_empty()) else {
        return Some(fields);
    };
    if let Ok(doc) = serde_yaml::from_str::<serde_yaml::Mapping>(front) {
        for (k, v) in doc {
            let Some(k) = k.as_str() else { continue };
            let key = k.to_ascii_lowercase();
            match v {
                serde_yaml::Value::String(s) => {
                    fields.scalars.insert(key, s);
                }
                serde_yaml::Value::Bool(b) => {
                    fields.scalars.insert(key, b.to_string());
                }
                serde_yaml::Value::Number(n) => {
                    fields.scalars.insert(key, n.to_string());
                }
                serde_yaml::Value::Sequence(items) => {
                    let list: Vec<String> = items
                        .iter()
                        .filter_map(|x| match x {
                            serde_yaml::Value::String(s) => Some(s.trim().to_string()),
                            serde_yaml::Value::Number(n) => Some(n.to_string()),
                            serde_yaml::Value::Bool(b) => Some(b.to_string()),
                            _ => None,
                        })
                        .filter(|s| !s.is_empty())
                        .collect();
                    fields.lists.insert(key, list);
                }
                _ => continue,
            }
        }
        return Some(fields);
    }
    // Lenient fallback for frontmatter with unquoted colons (e.g. `description: Foo: bar`).
    let mut current_list_key: Option<String> = None;
    let mut current_scalar_key: Option<String> = None;
    for raw_line in front.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
            if let Some(item) = trimmed.strip_prefix("- ")
                && let Some(k) = &current_list_key
            {
                let clean = item.trim().trim_matches('"').trim_matches('\'').to_string();
                if !clean.is_empty() {
                    fields.lists.entry(k.clone()).or_default().push(clean);
                }
                continue;
            }
            if let Some(k) = &current_scalar_key {
                let entry = fields.scalars.entry(k.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(trimmed);
                continue;
            }
        }
        current_list_key = None;
        current_scalar_key = None;
        let Some((k, v)) = raw_line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if val.is_empty() {
            current_list_key = Some(key);
        } else if matches!(val, "|" | ">" | "|-" | ">-") {
            current_scalar_key = Some(key);
        } else {
            let clean = val.trim_matches('"').trim_matches('\'').to_string();
            fields.scalars.insert(key, clean);
        }
    }
    Some(fields)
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
            if p.is_symlink() {
                continue;
            } else if p.is_dir() {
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

    #[test]
    fn frontmatter_handles_numeric_disable_parenthesized_tools_and_unquoted_colons() {
        let ws = tempfile::tempdir().unwrap();
        write(
            &ws.path().join(".ris/skills/strict/SKILL.md"),
            "---\nname: strict\ndescription: Strict check\ndisable-model-invocation: 1\nallowed-tools:\n  - Bash(git status)\n  - Read\n---\nBody.\n",
        );
        write(
            &ws.path().join(".ris/skills/colon/SKILL.md"),
            "---\nname: colon\ndescription: Lint: run checks: fast\nallowed-tools: Bash(git diff), Read\n---\nColon body.\n",
        );
        let reg = SkillRegistry::discover(ws.path(), None, &[]);
        let strict = reg.get("strict").expect("strict skill parsed");
        assert!(strict.disable_model_invocation);
        assert_eq!(
            strict.allowed_tools.as_deref(),
            Some(&["Bash(git status)".to_string(), "Read".to_string()][..])
        );
        let colon = reg.get("colon").expect("unquoted colon skill parsed");
        assert_eq!(colon.description, "Lint: run checks: fast");
        assert_eq!(
            colon.allowed_tools.as_deref(),
            Some(&["Bash(git diff)".to_string(), "Read".to_string()][..])
        );
    }
}
