// Git source URLs: the `git:`/protocol forms a package spec may use, and the ref they pin.
//
// `utils/git.ts` decides whether a package spec names a git repository, what to clone, and which
// branch, tag or commit it pins. Two thirds of it are its own rules ([`split_ref`],
// [`build_git_source`], [`parse_generic_git_url`]); the middle third delegates to the npm package
// `hosted-git-info`, which recognises GitHub, Bitbucket, GitLab, Gist and SourceHut URLs (including
// the `user/repo` shorthand) and pulls out the owner, project and committish.
//
// ## Why `hosted-git-info` is ported here
//
// It is a pure string and URL package with no Node API behind it, and the port needs only one of its
// functions: `fromUrl`'s owner/project/committish extraction for the five hosts. That is what
// [`hosted_git_info`] reimplements, following the package's own `parse-url`, `from-url` and `hosts`
// modules in that order, so the answer for any URL matches. The rest of the package (the `ssh()`,
// `browse()`, `tarball()` URL builders) is not used here and is not ported.
//
// `new URL` is [`url::Url`], which implements the same WHATWG parsing. `decodeURIComponent` is
// [`decode_uri_component`]: it fails where the original's does, on a malformed escape or invalid
// UTF-8, and the failure is meaningful because a throwing decode turns a candidate into "not a
// hosted URL".
//
// ## Ref handling
//
// A ref is whatever follows the last `@` before any `#`: `github:user/repo@v1`. It is split off
// before the URL is examined, so the hosted-URL parser never sees it, and it becomes
// [`GitSource::pinned`].

use url::Url;

/// A parsed git source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitSource {
    /// The clone URL, always usable as-is for `git clone` and without the ref suffix.
    pub repo: String,
    /// The host's domain, e.g. `github.com`.
    pub host: String,
    /// The repository path on the host, e.g. `user/repo`.
    pub path: String,
    /// The branch, tag or commit the spec pinned, when it named one.
    pub spec_ref: Option<String>,
    /// Whether `spec_ref` was named. [`GitSource::spec_ref`] being `None` is not the same thing: a
    /// hosted URL's empty committish is also absent, and `dpi update` only reconciles a pinned
    /// checkout.
    pub pinned: bool,
}

/// Parses a package spec as a git source, or `None` when it is not one.
///
/// With a `git:` prefix every historical shorthand is accepted (`git:github:user/repo`,
/// `git:user/repo`, `git:git@host:user/repo`). Without it only an explicit protocol URL is accepted,
/// so a bare word is never mistaken for a repository.
#[must_use]
pub fn parse_git_url(source: &str) -> Option<GitSource> {
    let trimmed = source.trim();
    let has_git_prefix = trimmed.starts_with("git:");
    let url = if has_git_prefix {
        trimmed[4..].trim()
    } else {
        trimmed
    };

    if !has_git_prefix && !has_git_protocol(url) {
        return None;
    }

    let split = split_ref(url);

    let mut hosted_candidates: Vec<String> = Vec::new();
    if let Some(spec_ref) = &split.spec_ref {
        hosted_candidates.push(format!("{}#{}", split.repo, spec_ref));
    }
    hosted_candidates.push(url.to_owned());
    for candidate in &hosted_candidates {
        let Some(info) = hosted_git_info(candidate) else {
            continue;
        };
        if split.spec_ref.is_some() && info.project.contains('@') {
            continue;
        }
        let use_https_prefix = !(split.repo.starts_with("http://")
            || split.repo.starts_with("https://")
            || split.repo.starts_with("ssh://")
            || split.repo.starts_with("git://")
            || split.repo.starts_with("git@"));
        let repo = if use_https_prefix {
            format!("https://{}", split.repo)
        } else {
            split.repo.clone()
        };
        return build_git_source(BuildArgs {
            repo,
            host: info.domain.clone(),
            path: format!(
                "{}/{}",
                info.user.as_deref().unwrap_or("null"),
                info.project
            ),
            spec_ref: info.committish_or(&split.spec_ref),
        });
    }

    // A bare host/path form only reaches the hosted parser through the `https://` candidate, which
    // is why this second pass exists rather than reusing the first.
    let mut https_candidates: Vec<String> = Vec::new();
    if let Some(spec_ref) = &split.spec_ref {
        https_candidates.push(format!("https://{}#{}", split.repo, spec_ref));
    }
    https_candidates.push(format!("https://{url}"));
    for candidate in &https_candidates {
        let Some(info) = hosted_git_info(candidate) else {
            continue;
        };
        if split.spec_ref.is_some() && info.project.contains('@') {
            continue;
        }
        return build_git_source(BuildArgs {
            repo: format!("https://{}", split.repo),
            host: info.domain.clone(),
            path: format!(
                "{}/{}",
                info.user.as_deref().unwrap_or("null"),
                info.project
            ),
            spec_ref: info.committish_or(&split.spec_ref),
        });
    }

    parse_generic_git_url(url)
}

/// `^(https?|ssh|git)://`, case-insensitive.
fn has_git_protocol(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "ssh://", "git://"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// A URL split into its clone form and its ref.
struct SplitRef {
    /// The clone URL without the ref.
    repo: String,
    /// The ref, when one was named.
    spec_ref: Option<String>,
}

/// Splits a ref off a URL, in each of the three forms a package spec may take.
fn split_ref(url: &str) -> SplitRef {
    if let Some((host, rest)) = scp_like(url) {
        // `git@host:path[@ref]`.
        if let Some(separator) = rest.find('@') {
            let (repo_path, spec_ref) = (&rest[..separator], &rest[separator + 1..]);
            if !repo_path.is_empty() && !spec_ref.is_empty() {
                return SplitRef {
                    repo: format!("git@{host}:{repo_path}"),
                    spec_ref: Some(spec_ref.to_owned()),
                };
            }
        }
        return SplitRef {
            repo: url.to_owned(),
            spec_ref: None,
        };
    }

    if url.contains("://") {
        let Ok(mut parsed) = Url::parse(url) else {
            return SplitRef {
                repo: url.to_owned(),
                spec_ref: None,
            };
        };
        let path = parsed.path().trim_start_matches('/').to_owned();
        if let Some(separator) = path.find('@') {
            let (repo_path, spec_ref) = (
                path[..separator].to_owned(),
                path[separator + 1..].to_owned(),
            );
            if !repo_path.is_empty() && !spec_ref.is_empty() {
                parsed.set_path(&format!("/{repo_path}"));
                return SplitRef {
                    repo: parsed.to_string().trim_end_matches('/').to_owned(),
                    spec_ref: Some(spec_ref.to_owned()),
                };
            }
        }
        return SplitRef {
            repo: url.to_owned(),
            spec_ref: None,
        };
    }

    // `host/user/repo[@ref]`.
    let Some(slash) = url.find('/') else {
        return SplitRef {
            repo: url.to_owned(),
            spec_ref: None,
        };
    };
    let host = &url[..slash];
    let rest = &url[slash + 1..];
    if let Some(separator) = rest.find('@') {
        let (repo_path, spec_ref) = (&rest[..separator], &rest[separator + 1..]);
        if !repo_path.is_empty() && !spec_ref.is_empty() {
            return SplitRef {
                repo: format!("{host}/{repo_path}"),
                spec_ref: Some(spec_ref.to_owned()),
            };
        }
    }
    SplitRef {
        repo: url.to_owned(),
        spec_ref: None,
    }
}

/// `^git@([^:]+):(.+)$`: the scp-like form's host and its path.
fn scp_like(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("git@")?;
    let colon = rest.find(':')?;
    let host = &rest[..colon];
    let path = &rest[colon + 1..];
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host, path))
}

/// The arguments [`build_git_source`] validates.
struct BuildArgs {
    repo: String,
    host: String,
    path: String,
    spec_ref: Option<String>,
}

/// A source, or `None` when its host or path could escape the directory a checkout goes into.
fn build_git_source(args: BuildArgs) -> Option<GitSource> {
    if args.path.starts_with('/') {
        return None;
    }
    let normalized_path = args
        .path
        .strip_suffix(".git")
        .unwrap_or(&args.path)
        .trim_start_matches('/');
    if args.host.is_empty() || normalized_path.is_empty() || normalized_path.split('/').count() < 2
    {
        return None;
    }
    if has_unsafe_git_install_part(&args.host, false)
        || has_unsafe_git_install_part(normalized_path, true)
    {
        return None;
    }
    let pinned = args.spec_ref.is_some();
    Some(GitSource {
        repo: args.repo,
        host: args.host,
        path: normalized_path.to_owned(),
        spec_ref: args.spec_ref,
        pinned,
    })
}

/// Whether a host or path component could write outside the checkout directory.
///
/// Both the raw and the percent-decoded text are checked: `..%2f..` decodes to an escaping path
/// after the URL layer has stopped looking at it.
fn has_unsafe_git_install_part(value: &str, allow_slash: bool) -> bool {
    let Some(decoded) = decode_uri_component(value) else {
        return true;
    };
    for candidate in [value, decoded.as_str()] {
        if candidate.contains('\0') || candidate.contains('\\') || candidate.starts_with('/') {
            return true;
        }
        if !allow_slash && candidate.contains('/') {
            return true;
        }
        if candidate.split('/').any(|segment| segment == "..") {
            return true;
        }
    }
    false
}

/// Two-thirds of `decodeURIComponent`: percent escapes decoded, `+` left alone, and `None` where the
/// original throws (`URIError`).
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let high = hex_digit(high)?;
            let low = hex_digit(low)?;
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// One hex digit.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `parseGenericGitUrl`: the fallback for a host `hosted-git-info` does not know.
fn parse_generic_git_url(url: &str) -> Option<GitSource> {
    let split = split_ref(url);
    let repo_without_ref = &split.repo;
    let mut repo = repo_without_ref.clone();
    let host;
    let path;

    if let Some((scp_host, scp_path)) = scp_like(repo_without_ref) {
        host = scp_host.to_owned();
        path = scp_path.to_owned();
    } else if has_git_protocol(repo_without_ref) {
        let parsed = Url::parse(repo_without_ref).ok()?;
        host = parsed.host_str()?.to_owned();
        path = parsed.path().trim_start_matches('/').to_owned();
    } else {
        let slash = repo_without_ref.find('/')?;
        host = repo_without_ref[..slash].to_owned();
        path = repo_without_ref[slash + 1..].to_owned();
        if !host.contains('.') && host != "localhost" {
            return None;
        }
        repo = format!("https://{repo_without_ref}");
    }

    build_git_source(BuildArgs {
        repo,
        host,
        path,
        spec_ref: split.spec_ref,
    })
}

/// What `hosted-git-info.fromUrl` pulls out of a URL the port needs.
struct HostedInfo {
    /// The host's domain as the package records it, which is the clone URL's host for a known host.
    domain: String,
    /// The owner, when the host's URL shape has one.
    user: Option<String>,
    /// The project (repository) name.
    project: String,
    /// The committish the URL named, when it did.
    committish: Option<String>,
}

impl HostedInfo {
    /// The committish if the URL carried one, else the ref split off the spec.
    ///
    /// The original's `info.committish || split.ref || undefined`: an empty committish is absent, so
    /// a URL without a fragment does not count as pinned.
    fn committish_or(&self, spec_ref: &Option<String>) -> Option<String> {
        self.committish
            .clone()
            .filter(|value| !value.is_empty())
            .or_else(|| spec_ref.clone())
    }
}

/// One host's URL rules, from `hosted-git-info`'s `hosts` table.
struct Host {
    /// The host name `fromUrl` keys on, which is also the `type` of the `GitHost` it returns.
    name: &'static str,
    /// The protocols this host answers on.
    protocols: &'static [&'static str],
    /// The domain the clone URL uses.
    domain: &'static str,
    /// How this host's URL shape is read into owner, project and committish.
    extract: fn(&Url) -> Option<Extracted>,
}

/// The parts a host's `extract` returns.
struct Extracted {
    user: Option<String>,
    project: String,
    committish: Option<String>,
}

/// The five hosts `hosted-git-info` knows, in the order its table registers them.
const HOSTS: &[Host] = &[
    Host {
        name: "github",
        protocols: &["git:", "http:", "git+ssh:", "git+https:", "ssh:", "https:"],
        domain: "github.com",
        extract: extract_github,
    },
    Host {
        name: "bitbucket",
        protocols: &["git+ssh:", "git+https:", "ssh:", "https:"],
        domain: "bitbucket.org",
        extract: extract_bitbucket,
    },
    Host {
        name: "gitlab",
        protocols: &["git+ssh:", "git+https:", "ssh:", "https:"],
        domain: "gitlab.com",
        extract: extract_gitlab,
    },
    Host {
        name: "gist",
        protocols: &["git:", "git+ssh:", "git+https:", "ssh:", "https:"],
        domain: "gist.github.com",
        extract: extract_gist,
    },
    Host {
        name: "sourcehut",
        protocols: &["git+ssh:", "https:"],
        domain: "git.sr.ht",
        extract: extract_sourcehut,
    },
];

/// `hosted-git-info.fromUrl`: the owner, project and committish of a URL for a known host.
fn hosted_git_info(git_url: &str) -> Option<HostedInfo> {
    if git_url.is_empty() {
        return None;
    }
    let corrected = if is_github_shorthand(git_url) {
        format!("github:{git_url}")
    } else {
        git_url.to_owned()
    };
    let parsed = parse_hosted_url(&corrected)?;

    let scheme = format!("{}:", parsed.scheme());
    let hostname = parsed.host_str().map(str::to_ascii_lowercase);
    let shortcut_host = HOSTS
        .iter()
        .find(|host| format!("{}:", host.name) == scheme);
    let domain_host = hostname.as_deref().and_then(|hostname| {
        let hostname = hostname.strip_prefix("www.").unwrap_or(hostname);
        HOSTS.iter().find(|host| host.domain == hostname)
    });

    if let Some(host) = shortcut_host {
        // The `user/repo` shorthand: the path is the owner and project, and any auth is ignored.
        let mut pathname = parsed.path().trim_start_matches('/');
        if let Some(first_at) = pathname.find('@') {
            pathname = &pathname[first_at + 1..];
        }
        let (user, project) = match pathname.rfind('/') {
            Some(last_slash) => (Some(&pathname[..last_slash]), &pathname[last_slash + 1..]),
            None => (None, pathname),
        };
        let user = optional_decoded(user.filter(|text| !text.is_empty()))?;
        let mut project = decode_uri_component(project)?;
        if project.ends_with(".git") {
            project.truncate(project.len() - 4);
        }
        let committish = optional_decoded(parsed.fragment())?;
        return Some(HostedInfo {
            domain: host.domain.to_owned(),
            user,
            project,
            committish,
        });
    }

    let host = domain_host?;
    if !host.protocols.contains(&scheme.as_str()) {
        return None;
    }
    let extracted = (host.extract)(&parsed)?;
    let user = optional_decoded(extracted.user.as_deref())?;
    let project = decode_uri_component(&extracted.project)?;
    let committish = optional_decoded(extracted.committish.as_deref())?;
    Some(HostedInfo {
        domain: host.domain.to_owned(),
        user,
        project,
        committish,
    })
}

/// `value && decodeURIComponent(value)`: `None` inside the result when there is nothing to decode,
/// and the whole thing `None` when the decode throws.
fn optional_decoded(value: Option<&str>) -> Option<Option<String>> {
    match value {
        Some(text) => decode_uri_component(text).map(Some),
        None => Some(None),
    }
}

/// `isGitHubShorthand`: whether a spec is `user/repo` rather than a URL.
///
/// Every clause is a way to avoid mistaking a file path, a scoped package or a protocol URL for the
/// shorthand, so each one has to keep its position.
fn is_github_shorthand(argument: &str) -> bool {
    let first_hash = argument.find('#');
    let first_slash = argument.find('/');
    let second_slash =
        first_slash.and_then(|slash| argument[slash + 1..].find('/').map(|next| next + slash + 1));
    let first_colon = argument.find(':');
    let first_space = argument.find(|character: char| character.is_whitespace());
    let first_at = argument.find('@');

    let space_only_after_hash =
        first_space.is_none() || (first_hash.is_some() && first_space > first_hash);
    let at_only_after_hash = first_at.is_none() || (first_hash.is_some() && first_at > first_hash);
    let colon_only_after_hash =
        first_colon.is_none() || (first_hash.is_some() && first_colon > first_hash);
    let second_slash_only_after_hash =
        second_slash.is_none() || (first_hash.is_some() && second_slash > first_hash);
    let has_slash = first_slash.is_some_and(|slash| slash > 0);
    let does_not_end_with_slash = match first_hash {
        Some(hash) => !argument[..hash].ends_with('/'),
        None => !argument.ends_with('/'),
    };
    let does_not_start_with_dot = !argument.starts_with('.');

    space_only_after_hash
        && has_slash
        && does_not_end_with_slash
        && does_not_start_with_dot
        && at_only_after_hash
        && colon_only_after_hash
        && second_slash_only_after_hash
}

/// `parse-url`: correct the protocol, then parse, then try the URL corrections.
fn parse_hosted_url(git_url: &str) -> Option<Url> {
    let with_protocol = correct_protocol(git_url);
    Url::parse(&with_protocol)
        .ok()
        .or_else(|| Url::parse(&correct_url(&with_protocol)).ok())
}

/// `known protocols`, which are the ones the host table registers plus `hosted-git-info`'s defaults.
fn is_known_protocol(protocol: &str) -> bool {
    if HOSTS
        .iter()
        .any(|host| format!("{}:", host.name) == protocol)
    {
        return true;
    }
    matches!(
        protocol,
        "git+ssh:" | "ssh:" | "git+https:" | "git:" | "http:" | "https:" | "git+http:"
    )
}

/// `correctProtocol`: insert the `//` a scheme-only URL is missing.
fn correct_protocol(argument: &str) -> String {
    let Some(first_colon) = argument.find(':') else {
        // No colon at all: the original's `slice(0, 0) + "//" + the rest`, which is not a URL and
        // fails to parse either way.
        return format!("//{argument}");
    };
    let protocol = &argument[..=first_colon];
    if is_known_protocol(protocol) {
        return argument.to_owned();
    }
    if argument[first_colon..].starts_with("://") {
        return argument.to_owned();
    }
    match argument.find('@') {
        Some(first_at) if first_at > first_colon => format!("git+ssh://{argument}"),
        Some(_) => argument.to_owned(),
        None => format!(
            "{}//{}",
            &argument[..=first_colon],
            &argument[first_colon + 1..]
        ),
    }
}

/// `correctUrl`: turn an scp-like URL into one `new URL` accepts.
fn correct_url(git_url: &str) -> String {
    let mut adjusted = git_url.to_owned();
    let first_at = last_index_of_before(&adjusted, '@', '#').map_or(-1, |index| index as i64);
    if let Some(last_colon) = last_index_of_before(&adjusted, ':', '#') {
        if (last_colon as i64) > first_at {
            // The last colon is a path separator, not a port: `host:user/repo`.
            adjusted = format!(
                "{}/{}",
                &adjusted[..last_colon],
                &adjusted[last_colon + 1..]
            );
        }
    }
    if last_index_of_before(&adjusted, ':', '#').is_none() && !adjusted.contains("//") {
        adjusted = format!("git+ssh://{adjusted}");
    }
    adjusted
}

/// `lastIndexOfBefore`: the last `character` at or before the first `before` (or the whole string).
fn last_index_of_before(text: &str, character: char, before: char) -> Option<usize> {
    let limit = text.find(before).unwrap_or(text.len());
    text[..limit].rfind(character)
}

/// `extract` for `github.com`: `user/project[/tree/committish]`.
fn extract_github(url: &Url) -> Option<Extracted> {
    let segments: Vec<&str> = url.path().split('/').take(5).collect();
    let user = segments.get(1).copied().filter(|text| !text.is_empty());
    let mut project = segments.get(2).copied().filter(|text| !text.is_empty());
    let kind = segments.get(3).copied().filter(|text| !text.is_empty());
    let mut committish = segments.get(4).copied();

    if kind.is_some_and(|kind| kind != "tree") {
        return None;
    }
    if kind.is_none() {
        committish = url.fragment();
    }
    project = project.map(|project| project.strip_suffix(".git").unwrap_or(project));
    if user.is_none() || project.is_none() {
        return None;
    }
    Some(Extracted {
        user: user.map(str::to_owned),
        project: project?.to_owned(),
        committish: committish.map(str::to_owned),
    })
}

/// `extract` for `bitbucket.org`: `user/project[/get/committish]`.
fn extract_bitbucket(url: &Url) -> Option<Extracted> {
    let segments: Vec<&str> = url.path().split('/').take(4).collect();
    let user = segments.get(1).copied().filter(|text| !text.is_empty());
    let project = segments.get(2).copied().filter(|text| !text.is_empty());
    if segments.get(3).copied() == Some("get") {
        return None;
    }
    let project = project.map(|project| project.strip_suffix(".git").unwrap_or(project));
    if user.is_none() || project.is_none() {
        return None;
    }
    Some(Extracted {
        user: user.map(str::to_owned),
        project: project?.to_owned(),
        committish: url.fragment().map(str::to_owned),
    })
}

/// `extract` for `gitlab.com`: the owner is every segment but the last, so groups work.
fn extract_gitlab(url: &Url) -> Option<Extracted> {
    let path = url.path().trim_start_matches('/');
    if path.contains("/-/") || path.contains("/archive.tar.gz") {
        return None;
    }
    let mut segments: Vec<&str> = path.split('/').collect();
    let project = segments.pop().filter(|text| !text.is_empty())?;
    let project = project.strip_suffix(".git").unwrap_or(project);
    let user = segments.join("/");
    if user.is_empty() {
        return None;
    }
    Some(Extracted {
        user: Some(user),
        project: project.to_owned(),
        committish: url.fragment().map(str::to_owned),
    })
}

/// `extract` for `gist.github.com`: one path segment is the gist, two are owner and gist.
fn extract_gist(url: &Url) -> Option<Extracted> {
    let segments: Vec<&str> = url.path().split('/').take(4).collect();
    let first = segments.get(1).copied().filter(|text| !text.is_empty());
    let second = segments.get(2).copied().filter(|text| !text.is_empty());
    if segments.get(3).copied() == Some("raw") {
        return None;
    }
    let (user, project) = match second {
        Some(project) => (first, project),
        None => (None, first?),
    };
    let project = project.strip_suffix(".git").unwrap_or(project);
    Some(Extracted {
        user: user.map(str::to_owned),
        project: project.to_owned(),
        committish: url.fragment().map(str::to_owned),
    })
}

/// `extract` for `git.sr.ht`: `user/project[/archive]`.
fn extract_sourcehut(url: &Url) -> Option<Extracted> {
    let segments: Vec<&str> = url.path().split('/').take(4).collect();
    let user = segments.get(1).copied().filter(|text| !text.is_empty());
    let project = segments.get(2).copied().filter(|text| !text.is_empty());
    if segments.get(3).copied() == Some("archive") {
        return None;
    }
    let project = project.map(|project| project.strip_suffix(".git").unwrap_or(project));
    if user.is_none() || project.is_none() {
        return None;
    }
    Some(Extracted {
        user: user.map(str::to_owned),
        project: project?.to_owned(),
        committish: url.fragment().map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(repo: &str, host: &str, path: &str, spec_ref: Option<&str>) -> GitSource {
        GitSource {
            repo: repo.to_owned(),
            host: host.to_owned(),
            path: path.to_owned(),
            spec_ref: spec_ref.map(str::to_owned),
            pinned: spec_ref.is_some(),
        }
    }

    #[test]
    fn an_https_url_names_its_host_and_path() {
        assert_eq!(
            parse_git_url("https://github.com/user/repo"),
            Some(source(
                "https://github.com/user/repo",
                "github.com",
                "user/repo",
                None
            ))
        );
    }

    #[test]
    fn a_ref_is_split_off_and_pins_the_source() {
        assert_eq!(
            parse_git_url("https://github.com/user/repo@v1.2.0"),
            Some(source(
                "https://github.com/user/repo",
                "github.com",
                "user/repo",
                Some("v1.2.0")
            ))
        );
    }

    #[test]
    fn the_git_prefix_accepts_the_shorthand() {
        assert_eq!(
            parse_git_url("git:user/repo"),
            Some(source("https://user/repo", "github.com", "user/repo", None))
        );
    }

    #[test]
    fn a_bare_word_is_not_a_git_source() {
        assert_eq!(parse_git_url("user/repo"), None);
        assert_eq!(parse_git_url("lodash"), None);
    }

    #[test]
    fn an_escaping_path_is_refused() {
        assert_eq!(parse_git_url("https://github.com/user/../outside"), None);
        assert_eq!(parse_git_url("git:git@github.com:user/%2e%2e%2fetc"), None);
    }

    #[test]
    fn an_scp_url_keeps_its_own_clone_form() {
        // The clone URL is only given the `https://` prefix when it had no protocol and was not the
        // scp form, so an scp spec stays cloneable exactly as written.
        assert_eq!(
            parse_git_url("git:git@github.com:user/repo.git"),
            Some(source(
                "git@github.com:user/repo.git",
                "github.com",
                "user/repo",
                None
            ))
        );
    }
}
