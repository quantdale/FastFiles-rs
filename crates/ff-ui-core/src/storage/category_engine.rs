//! Extension-based file categorization matching `CategoryEngine.h/.cpp`.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CategoryDefinition {
    pub id: String,
    pub display_name: String,
    /// Lowercase extensions with leading dot (e.g. `.mp4`).
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CategoryMatch {
    pub category_id: String,
    pub category_name: String,
    pub matched: bool,
}

#[derive(Debug, Clone)]
pub struct CategoryEngine {
    categories: Vec<CategoryDefinition>,
    extension_to_category: BTreeMap<String, String>,
}

impl Default for CategoryEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CategoryEngine {
    #[must_use]
    pub fn new() -> Self {
        let mut engine = Self {
            categories: Vec::new(),
            extension_to_category: BTreeMap::new(),
        };
        engine.load_defaults();
        engine
    }

    pub fn load_defaults(&mut self) {
        self.categories.clear();
        self.extension_to_category.clear();

        let defaults: &[(&str, &str, &[&str])] = &[
            (
                "video",
                "Video",
                &[
                    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg",
                ],
            ),
            (
                "audio",
                "Audio",
                &[
                    "mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus", "aiff",
                ],
            ),
            (
                "image",
                "Image",
                &[
                    "jpg", "jpeg", "png", "bmp", "gif", "tiff", "tif", "webp", "ico", "svg",
                    "heic", "avif",
                ],
            ),
            (
                "document",
                "Document",
                &[
                    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf",
                    "txt", "md",
                ],
            ),
            (
                "archive",
                "Archive",
                &[
                    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "cab", "zst",
                ],
            ),
            (
                "executable",
                "Executable",
                &["exe", "dll", "msi", "bat", "cmd", "ps1", "com", "scr"],
            ),
            (
                "development",
                "Development",
                &[
                    "cpp", "c", "h", "hpp", "py", "js", "ts", "tsx", "jsx", "java", "cs", "go",
                    "rs", "rb", "php", "swift", "kt", "sql", "json", "xml", "yaml", "yml", "toml",
                ],
            ),
            (
                "vm-image",
                "VM Image",
                &["vhd", "vhdx", "vmdk", "qcow2", "vdi", "ova", "ovf"],
            ),
            (
                "game",
                "Game",
                &[
                    "rom", "bin", "cue", "gba", "nds", "sfc", "smc", "n64", "z64", "v64", "pak",
                    "wad",
                ],
            ),
        ];

        for &(id, name, exts) in defaults {
            let mut normalized = Vec::with_capacity(exts.len());
            for &ext in exts {
                let mut lower = ext.to_lowercase();
                if !lower.starts_with('.') {
                    lower.insert(0, '.');
                }
                self.extension_to_category
                    .insert(lower.clone(), id.to_owned());
                normalized.push(lower);
            }
            self.categories.push(CategoryDefinition {
                id: id.to_owned(),
                display_name: name.to_owned(),
                extensions: normalized,
            });
        }
    }

    pub fn load_from_settings(&mut self, categories: &[(String, String)]) -> bool {
        self.categories.clear();
        self.extension_to_category.clear();

        for (name, exts) in categories {
            let mut def = CategoryDefinition {
                id: name.clone(),
                display_name: name.clone(),
                extensions: Vec::new(),
            };
            for ext in exts.split(';') {
                if !ext.is_empty() {
                    let mut lower = ext.to_lowercase();
                    if !lower.starts_with('.') {
                        lower.insert(0, '.');
                    }
                    def.extensions.push(lower);
                }
            }
            if !def.extensions.is_empty() {
                self.categories.push(def);
            }
        }

        self.rebuild_extension_index();
        if self.categories.is_empty() {
            self.load_defaults();
        }
        true
    }

    pub fn set_categories(&mut self, categories: Vec<CategoryDefinition>) {
        self.categories = categories;
        self.rebuild_extension_index();
    }

    fn rebuild_extension_index(&mut self) {
        self.extension_to_category.clear();
        for cat in &self.categories {
            for ext in &cat.extensions {
                self.extension_to_category
                    .insert(ext.clone(), cat.id.clone());
            }
        }
    }

    #[must_use]
    pub fn save_to_settings(&self) -> Vec<(String, String)> {
        self.categories
            .iter()
            .map(|cat| (cat.id.clone(), cat.extensions.join(";")))
            .collect()
    }

    #[must_use]
    pub fn get_categories(&self) -> &[CategoryDefinition] {
        &self.categories
    }

    #[must_use]
    pub fn match_file(&self, file_name: &str) -> CategoryMatch {
        let Some(dot) = file_name.rfind('.') else {
            return CategoryMatch::default();
        };
        if dot + 1 >= file_name.len() {
            return CategoryMatch::default();
        }
        let ext = file_name[dot..].to_lowercase();
        let Some(cat_id) = self.extension_to_category.get(&ext) else {
            return CategoryMatch::default();
        };
        let cat_name = self
            .categories
            .iter()
            .find(|c| &c.id == cat_id)
            .map(|c| c.display_name.clone())
            .unwrap_or_default();
        CategoryMatch {
            category_id: cat_id.clone(),
            category_name: cat_name,
            matched: true,
        }
    }

    #[must_use]
    pub fn matches(&self, file_name: &str, category_id: &str) -> bool {
        if category_id.is_empty() {
            return true;
        }
        let m = self.match_file(file_name);
        let configured = self.categories.iter().any(|c| c.id == category_id);
        if configured {
            return m.matched && m.category_id == category_id;
        }
        (category_id == "other" || category_id == self.uncategorized_filter_id()) && !m.matched
    }

    #[must_use]
    pub fn uncategorized_filter_id(&self) -> String {
        let mut id = ".ff-uncategorized".to_owned();
        while self.categories.iter().any(|c| c.id == id) {
            id.push('_');
        }
        id
    }
}
