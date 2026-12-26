//! Sorts apps and sites into a few kinds of activity.

use std::collections::BTreeMap;

pub const ALL: [&str; 8] =
    ["Coding", "Documents", "Messages and calls", "Browsing", "Media and social", "Design", "AI tools", "Other"];

const BROWSERS: &[&str] = &["chrome", "edge", "firefox", "brave", "opera", "vivaldi", "arc"];

// First match wins. Sites are matched against the window title, in browsers only.
const SITES: &[(&str, &[&str])] = &[
    ("Media and social", &["youtube", "netflix", "prime video", "twitch", "tiktok", "instagram", "facebook", "reddit", "/ x", "pinterest", "spotify", "disney+", "hotstar"]),
    ("Messages and calls", &["gmail", "outlook", "whatsapp", "slack", "teams", "discord", "telegram", "messenger", "google meet", "meet -", "zoom", "linkedin"]),
    ("AI tools", &["chatgpt", "claude", "gemini", "perplexity", "copilot"]),
    ("Coding", &["github", "gitlab", "stack overflow", "localhost", "127.0.0.1", "vercel", "npm", "docs.rs", "crates.io", "mdn"]),
    ("Design", &["figma", "canva", "dribbble", "behance"]),
    ("Documents", &["google docs", "google sheets", "google slides", "notion", "overleaf", "confluence"]),
];

const APPS: &[(&str, &[&str])] = &[
    ("Coding", &["visual studio", "code", "cursor", "antigravity", "intellij", "pycharm", "webstorm", "android studio", "terminal", "powershell", "cmd", "windows command", "docker", "postman", "github", "sublime", "vim", "dbeaver", "mysql workbench"]),
    ("AI tools", &["claude", "chatgpt", "ollama", "lm studio", "copilot"]),
    ("Messages and calls", &["whatsapp", "slack", "teams", "discord", "telegram", "zoom", "outlook", "thunderbird", "signal", "skype"]),
    ("Design", &["figma", "photoshop", "illustrator", "blender", "premiere", "after effects", "davinci", "canva", "gimp", "inkscape", "lightroom"]),
    ("Documents", &["word", "excel", "powerpoint", "onenote", "notion", "obsidian", "acrobat", "notepad", "libreoffice", "pdf"]),
    ("Media and social", &["spotify", "vlc", "netflix", "steam", "epic games", "xbox", "media player", "tiktok", "instagram"]),
];

fn find(table: &[(&'static str, &[&str])], text: &str) -> Option<&'static str> {
    table.iter().find(|(_, words)| words.iter().any(|w| text.contains(w))).map(|(c, _)| *c)
}

pub fn is_browser(app: &str) -> bool {
    let a = app.to_lowercase();
    BROWSERS.iter().any(|b| a.split_whitespace().any(|w| w == *b))
}

pub fn of(app: &str, title: &str, own: &BTreeMap<String, String>) -> &'static str {
    if let Some(c) = own.get(app).and_then(|c| ALL.iter().find(|a| *a == c)) {
        return c;
    }
    if is_browser(app) {
        return find(SITES, &title.to_lowercase()).unwrap_or("Browsing");
    }
    find(APPS, &app.to_lowercase()).unwrap_or("Other")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_apps_and_sites() {
        let mut own = BTreeMap::new();
        assert_eq!(of("Visual Studio Code", "main.rs", &own), "Coding");
        assert_eq!(of("Google Chrome", "Lofi - YouTube", &own), "Media and social");
        assert_eq!(of("Google Chrome", "Train times", &own), "Browsing");
        assert_eq!(of("Search Architect", "", &own), "Other");
        own.insert("Search Architect".into(), "Design".into());
        assert_eq!(of("Search Architect", "", &own), "Design");
    }
}
