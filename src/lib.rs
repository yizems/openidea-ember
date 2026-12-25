//! OpenIDEA plugin for Ember.js.
//!
//! Two layers:
//! 1. Declarative contributions in `plugin.toml` / `languages/*.toml` start
//!    `@ember-tooling/ember-language-server` (stdio) in Ember projects.
//! 2. Rust providers resolve Ember's dynamic `this` in classic `extend({...})`
//!    objects: `this.get('x')`, `this.x`, `this.send('action')`, `get(this, 'x')`,
//!    mixins, computed properties and service injections.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use openidea_plugin::hover::{Hover, HoverProvider};
use openidea_plugin::language_features::{CodeLens, LanguageFeatures};
use openidea_plugin::indexing::{Anchor, Document as IndexDocument, DocumentIndexer, Edges};
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, Providers};
use openidea_plugin::{Error, Event, Invocation, Location, PickItem, Plugin, Position, Range, host, register_plugin, text};

mod ember;
use ember::{DocumentModel, MemberKind, ProjectAccess, ThisRefKind, parse_model, this_ref_at};

type DocCache = HashMap<String, (u64, Rc<DocumentModel>)>;
type FileCache = HashMap<String, Option<Rc<str>>>;
type ModelCache = HashMap<String, (u64, Rc<DocumentModel>)>;
type MemberCache = HashMap<(String, u64, usize, usize), Rc<Vec<ember::Member>>>;
type ServiceCache = Option<(String, Rc<Vec<String>>)>;
type AddonDepsCache = Option<(String, Rc<Vec<String>>, String)>;
type AddonServiceCache = Option<(String, HashMap<String, Option<String>>)>;
type ParsedIndex = Vec<(String, HashMap<String, Range>)>;
type TranslationCache = Option<(String, Rc<ParsedIndex>)>;
type CssCache = Option<(String, Rc<ParsedIndex>)>;
type EmberProjectCache = Option<(String, bool)>;

/// Cap probes for a single missing service so the ~50 ms provider budget is respected.
const MAX_ADDON_PROBES: usize = 320;
const MAX_DOC_CACHE: usize = 128;
const MAX_FILE_CACHE: usize = 4096;
const MAX_MODEL_CACHE: usize = 128;
const MAX_MEMBER_CACHE: usize = 128;

#[derive(Default)]
struct EmberPlugin {
    docs: RefCell<DocCache>,
    files: RefCell<FileCache>,
    models: RefCell<ModelCache>,
    members: RefCell<MemberCache>,
    services: RefCell<ServiceCache>,
    deps: RefCell<AddonDepsCache>,
    addon_services: RefCell<AddonServiceCache>,
    translations: RefCell<TranslationCache>,
    css: RefCell<CssCache>,
    ember_project: RefCell<EmberProjectCache>,
}

impl EmberPlugin {
    fn model(&self, doc: &Document) -> Rc<DocumentModel> {
        let mut cache = self.docs.borrow_mut();
        if let Some((version, model)) = cache.get(&doc.path)
            && *version == doc.version
        {
            return model.clone();
        }
        if cache.len() >= MAX_DOC_CACHE {
            let evict: Vec<String> = cache.keys().take(MAX_DOC_CACHE / 4).cloned().collect();
            for key in evict {
                cache.remove(&key);
            }
        }
        let model = if doc.text.len() > ember::MAX_INDEX_BYTES {
            Rc::new(DocumentModel {
                path: doc.path.clone(),
                text: String::new(),
                tokens: Vec::new(),
                bodies: Vec::new(),
                imports: Vec::new(),
                fingerprint: 0,
                line_starts: Vec::new(),
            })
        } else {
            Rc::new(parse_model(&doc.path, &doc.text))
        };
        cache.insert(doc.path.clone(), (doc.version, model.clone()));
        model
    }

    fn host_project(&self) -> HostProject<'_> {
        self.host_project_for(None)
    }

    /// All plugin features are active only inside Ember.js projects.
    fn enabled(&self, path: &str) -> bool {
        self.host_project_for(Some(path)).is_ember_project()
    }

    /// Providers without an invocation project (e.g. code lenses) still get
    /// the deepest open project containing `path`.
    fn host_project_for(&self, path: Option<&str>) -> HostProject<'_> {
        let project = host::invoking_project().or_else(|| path.and_then(host::project_of));
        let root = project.as_ref().and_then(|p| p.root().ok()).unwrap_or_default();
        HostProject { root, project, plugin: self }
    }

    fn lookup(
        &self,
        doc: &Document,
        at: Position,
    ) -> Option<(Rc<DocumentModel>, ember::ObjectBody, ember::ThisRef, HostProject<'_>)> {
        let project = self.host_project();
        let root = project.root.clone();
        let is_template = doc.language == "handlebars"
            || doc.path.ends_with(".hbs")
            || doc.path.ends_with(".handlebars");
        if is_template {
            let tpl = self.model(doc);
            let r = ember::template_ref_at(&tpl, at)?;
            for path in ember::template_backing_candidates(&doc.path, &root) {
                let Some(model) = project.model(&path) else { continue };
                if let Some(body) = model.bodies.first().cloned() {
                    return Some((model, body, r, project));
                }
            }
            return None;
        }
        if !doc.path.ends_with(".js")
            && !doc.path.ends_with(".ts")
            && !doc.path.ends_with(".gjs")
            && !doc.path.ends_with(".gts")
        {
            return None;
        }
        let model = self.model(doc);
        let r = this_ref_at(&model, at)?;
        let offset = text::offset(&doc.text, at)?;
        let body = model.body_at(offset)?.clone();
        Some((model, body, r, project))
    }

    fn translation_ref(&self, doc: &Document, at: Position) -> Option<ember::ThisRef> {
        if doc.language != "handlebars" && !doc.path.ends_with(".hbs") && !doc.path.ends_with(".handlebars") {
            return None;
        }
        let tpl = self.model(doc);
        let r = ember::template_ref_at(&tpl, at)?;
        (r.kind == ThisRefKind::Translation).then_some(r)
    }

    fn class_ref(&self, doc: &Document, at: Position) -> Option<(String, Range)> {
        if doc.language != "handlebars" && !doc.path.ends_with(".hbs") && !doc.path.ends_with(".handlebars") {
            return None;
        }
        let tpl = self.model(doc);
        ember::template_class_at(&tpl, at)
    }
}

/// Reads project files through `project.read` (optional capability) with caching.
struct HostProject<'a> {
    root: String,
    project: Option<host::Project>,
    plugin: &'a EmberPlugin,
}

impl HostProject<'_> {
    fn abs(&self, path: &str) -> String {
        if path.starts_with('/') || self.root.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{}", self.root.trim_end_matches('/'), path)
        }
    }

    fn service_paths(&self) -> Vec<String> {
        let Some(project) = &self.project else { return Vec::new() };
        project.find_files("app/services/**/*", 512).unwrap_or_default()
    }

    /// Follows an addon service re-export (`export { default } from 'my-addon/services/api'`)
    /// into `node_modules`, where the IDE's project index does not reach.
    fn follow_reexport(&self, path: &str) -> Option<String> {
        let model = self.model(path)?;
        let src = &model.text;
        let tokens = &model.tokens;
        let is_ident = |t: &ember::Token| t.kind != ember::TokenKind::Str;
        for i in 0..tokens.len() {
            if !is_ident(&tokens[i]) || tokens[i].text(src) != "export" {
                continue;
            }
            let end = (i + 8).min(tokens.len().saturating_sub(1));
            for j in (i + 1)..end {
                if is_ident(&tokens[j]) && tokens[j].text(src) == "from" && tokens[j + 1].kind == ember::TokenKind::Str {
                    let names = &tokens[i + 1..j];
                    if !names.iter().any(|t| t.text(src) == "default" || t.text(src) == "*") {
                        continue;
                    }
                    let spec = tokens[j + 1].text(src).clone();
                    let current = self.abs(path);
                    for candidate in ember::resolve_import_candidates(path, &spec, &self.root) {
                        if candidate == current || candidate == path {
                            continue;
                        }
                        if self.read_file(&candidate).is_some() {
                            return Some(candidate);
                        }
                    }
                }
            }
        }
        None
    }

    /// Dependency names from root `package.json`, prioritised by shared prefix with
    /// the app / requested service name so addon services are found with few probes.
    fn addon_deps(&self) -> (Rc<Vec<String>>, String) {
        let root = self.root.clone();
        if let Some((cached_root, deps, app_name)) = self.plugin.deps.borrow().as_ref()
            && cached_root == &root
        {
            return (deps.clone(), app_name.clone());
        }
        let mut deps = Vec::new();
        let mut app_name = String::new();
        let pkg_path = format!("{}/package.json", root.trim_end_matches('/'));
        if let Some(text) = self.read_file(&pkg_path)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        {
            app_name = json.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            for section in ["dependencies", "devDependencies"] {
                if let Some(map) = json.get(section).and_then(|v| v.as_object()) {
                    for name in map.keys() {
                        if !deps.contains(name) {
                            deps.push(name.clone());
                        }
                    }
                }
            }
        }
        let deps = Rc::new(deps);
        *self.plugin.deps.borrow_mut() = Some((root, deps.clone(), app_name.clone()));
        (deps, app_name)
    }

    /// Finds an addon's service file in `node_modules` without scanning the whole directory.
    fn addon_service(&self, name: &str) -> Option<String> {
        let root = self.root.clone();
        let key = name.to_owned();
        if let Some((cached_root, map)) = self.plugin.addon_services.borrow().as_ref()
            && cached_root == &root
            && let Some(result) = map.get(&key)
        {
            return result.clone();
        }
        let (cached_deps, app_name) = self.addon_deps();
        let mut deps = (*cached_deps).clone();
        let dash = ember::dashify(name);
        let common = |pkg: &str| {
            let app = pkg.chars().zip(app_name.chars()).take_while(|(x, y)| x == y).count();
            let svc = pkg.chars().zip(dash.chars()).take_while(|(x, y)| x == y).count();
            app.max(svc)
        };
        deps.sort_by(|a, b| common(b).cmp(&common(a)).then_with(|| a.cmp(b)));
        let base = root.trim_end_matches('/');
        let started = std::time::Instant::now();
        let mut probes = 0usize;
        let mut found = None;
        let mut complete = deps.len() <= 200;
        'probe: for pkg in deps.iter().take(200) {
            for dir in ["addon/services", "app/services", "src/services", "services"] {
                for ext in ["js", "ts"] {
                    if probes >= MAX_ADDON_PROBES || started.elapsed() > std::time::Duration::from_millis(20) {
                        complete = false;
                        break 'probe;
                    }
                    probes += 1;
                    let candidate = format!("{base}/node_modules/{pkg}/{dir}/{dash}.{ext}");
                    if self.read_file(&candidate).is_some() {
                        found = Some(candidate);
                        break 'probe;
                    }
                }
            }
        }
        if found.is_some() || complete {
            let mut cache = self.plugin.addon_services.borrow_mut();
            let entry = cache.get_or_insert_with(|| (root.clone(), HashMap::new()));
            if entry.0 != root {
                *entry = (root.clone(), HashMap::new());
            }
            entry.1.insert(key, found.clone());
        }
        found
    }

    /// Parsed translation keys per file, cached per project root.
    fn translation_index(&self) -> Rc<ParsedIndex> {
        let root = self.root.clone();
        if let Some((cached_root, index)) = self.plugin.translations.borrow().as_ref()
            && cached_root == &root
        {
            return index.clone();
        }
        let index = Rc::new(self.build_translation_index());
        *self.plugin.translations.borrow_mut() = Some((root, index.clone()));
        index
    }

    fn build_translation_index(&self) -> ParsedIndex {
        let Some(project) = &self.project else { return Vec::new() };
        let mut paths = Vec::new();
        for glob in ["translations/**/*", "app/translations/**/*"] {
            paths.extend(project.find_files(glob, 256).unwrap_or_default());
        }
        let mut index = Vec::new();
        for path in paths {
            if !(path.ends_with(".yaml") || path.ends_with(".yml") || path.ends_with(".json")) {
                continue;
            }
            if let Some(text) = self.read_file(&path) {
                let mut map = HashMap::new();
                for (key, range) in ember::translation_keys(&path, &text) {
                    map.entry(key).or_insert(range);
                }
                index.push((path, map));
            }
        }
        index
    }

    fn find_translation(&self, key: &str) -> Option<(String, Range)> {
        let index = self.translation_index();
        let is_english = |path: &str| {
            let lower = path.to_ascii_lowercase();
            lower.contains("/en.") || lower.contains("/en-") || lower.contains("/en_") || lower.contains("/en/")
        };
        for (path, map) in index.iter().filter(|(p, _)| is_english(p)).chain(index.iter()) {
            if let Some(range) = map.get(key) {
                return Some((path.clone(), *range));
            }
        }
        None
    }

    fn all_translation_keys(&self) -> Vec<String> {
        let index = self.translation_index();
        let mut keys = std::collections::HashSet::new();
        for (_, map) in index.iter() {
            keys.extend(map.keys().cloned());
        }
        let mut keys: Vec<String> = keys.into_iter().collect();
        keys.sort();
        keys
    }

    /// Parsed CSS classes per file, cached per project root.
    fn css_index(&self) -> Rc<ParsedIndex> {
        let root = self.root.clone();
        if let Some((cached_root, index)) = self.plugin.css.borrow().as_ref()
            && cached_root == &root
        {
            return index.clone();
        }
        let index = Rc::new(self.build_css_index());
        *self.plugin.css.borrow_mut() = Some((root, index.clone()));
        index
    }

    fn build_css_index(&self) -> ParsedIndex {
        let Some(project) = &self.project else { return Vec::new() };
        let mut paths = Vec::new();
        for glob in ["app/styles/**/*", "styles/**/*"] {
            paths.extend(project.find_files(glob, 512).unwrap_or_default());
        }
        let mut index = Vec::new();
        for path in paths {
            if !(path.ends_with(".css") || path.ends_with(".scss") || path.ends_with(".less")) {
                continue;
            }
            if let Some(text) = self.read_file(&path) {
                let mut map = HashMap::new();
                for (name, range) in ember::css_classes(&path, &text) {
                    map.entry(name).or_insert(range);
                }
                index.push((path, map));
            }
        }
        index
    }

    fn find_css_class(&self, name: &str) -> Option<(String, Range)> {
        for (path, map) in self.css_index().iter() {
            if let Some(range) = map.get(name) {
                return Some((path.clone(), *range));
            }
        }
        None
    }

    fn all_css_classes(&self) -> Vec<String> {
        let mut names = std::collections::HashSet::new();
        for (_, map) in self.css_index().iter() {
            names.extend(map.keys().cloned());
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        names
    }
}

impl HostProject<'_> {
    /// Whether the opened project is an Ember.js project, matching the ELS root markers.
    fn is_ember_project(&self) -> bool {
        let root = self.root.clone();
        if let Some((cached_root, enabled)) = self.plugin.ember_project.borrow().as_ref()
            && *cached_root == root
        {
            return *enabled;
        }
        let enabled = self.read_file("ember-cli-build.js").is_some()
            || self.read_file("package.json").is_some_and(|text| {
                serde_json::from_str::<serde_json::Value>(&text).is_ok_and(|json| {
                    ["dependencies", "devDependencies"].iter().any(|section| {
                        json.get(section).and_then(|v| v.as_object()).is_some_and(|map| {
                            map.contains_key("ember-source") || map.contains_key("ember-cli")
                        })
                    })
                })
            });
        *self.plugin.ember_project.borrow_mut() = Some((root, enabled));
        enabled
    }

    /// Existing sibling files of a route/controller/template/component.
    fn related_files(&self, path: &str) -> Vec<(ember::RelatedKind, String)> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (kind, candidate) in ember::related_file_candidates(path, &self.root) {
            if seen.insert(candidate.clone()) && self.read_file(&candidate).is_some() {
                out.push((kind, candidate));
            }
        }
        out
    }
}

impl ProjectAccess for HostProject<'_> {
    fn read_file(&self, path: &str) -> Option<String> {
        let abs = self.abs(path);
        if let Some(cached) = self.plugin.files.borrow().get(&abs) {
            return cached.as_ref().map(|s| s.to_string());
        }
        let text = self.project.as_ref().and_then(|p| p.read_file(&abs).ok());
        let mut cache = self.plugin.files.borrow_mut();
        if cache.len() >= MAX_FILE_CACHE {
            cache.clear();
        }
        cache.insert(abs, text.as_deref().map(Rc::from));
        text
    }

    fn model(&self, path: &str) -> Option<Rc<DocumentModel>> {
        let abs = self.abs(path);
        let text = self.read_file(&abs)?;
        let key = ember::fingerprint(&text);
        let mut cache = self.plugin.models.borrow_mut();
        if let Some((cached_key, model)) = cache.get(&abs)
            && *cached_key == key
        {
            return Some(model.clone());
        }
        if cache.len() >= MAX_MODEL_CACHE {
            let evict: Vec<String> = cache.keys().take(MAX_MODEL_CACHE / 4).cloned().collect();
            for k in evict {
                cache.remove(&k);
            }
        }
        let model = Rc::new(parse_model(&abs, &text));
        cache.insert(abs, (key, model.clone()));
        Some(model)
    }

    fn body_members(&self, doc: &DocumentModel, body: &ember::ObjectBody, root: &str) -> Vec<ember::Member> {
        let key = (doc.path.clone(), doc.fingerprint, body.start, body.end);
        if let Some(cached) = self.plugin.members.borrow().get(&key) {
            return cached.as_ref().clone();
        }
        let members = Rc::new(ember::collect_members(doc, body, self, root, &mut std::collections::HashSet::new(), 0));
        let mut cache = self.plugin.members.borrow_mut();
        if cache.len() >= MAX_MEMBER_CACHE {
            let evict: Vec<_> = cache.keys().take(MAX_MEMBER_CACHE / 4).cloned().collect();
            for k in evict {
                cache.remove(&k);
            }
        }
        cache.insert(key, members.clone());
        members.as_ref().clone()
    }

    fn find_service(&self, name: &str) -> Option<String> {
        let paths = {
            let cache = self.plugin.services.borrow();
            match cache.as_ref() {
                Some((root, paths)) if root == &self.root => paths.clone(),
                _ => {
                    drop(cache);
                    let paths = Rc::new(self.service_paths());
                    *self.plugin.services.borrow_mut() = Some((self.root.clone(), paths.clone()));
                    paths
                }
            }
        };
        let target = ember::dashify(name);
        if name.contains('/') {
            for candidate in ember::resolve_import_candidates("", name, &self.root) {
                if self.read_file(&candidate).is_some() {
                    return Some(candidate);
                }
            }
        }
        let from_app = paths.iter().find_map(|p| {
            let file_name = p.rsplit('/').next()?;
            let stem = file_name.split('.').next()?;
            let dir = p.rsplit_once('/').map(|(d, _)| d.rsplit('/').next()).flatten();
            let is_service_file = matches!(file_name, "service.js" | "service.ts");
            if (stem == target && !is_service_file) || (is_service_file && dir == Some(target.as_str())) {
                let path = self.abs(p);
                return Some(self.follow_reexport(&path).unwrap_or(path));
            }
            None
        });
        from_app.or_else(|| self.addon_service(&target))
    }
}

impl Plugin for EmberPlugin {
    fn run_command(&mut self, id: &str, ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "clear-cache" => {
                self.clear_all_caches();
                Ok(Some("Ember index cache cleared".into()))
            }
            "goto-related" => {
                let current = ctx.editor().map(|e| e.path());
                if !self.enabled(current.as_deref().unwrap_or("")) {
                    return Ok(None);
                }
                let target = match arg {
                    Some(path) => Some(path.to_owned()),
                    None => {
                        let current = ctx.editor().map(|e| e.path());
                        let candidates = current
                            .as_deref()
                            .map(|p| self.host_project().related_files(p))
                            .unwrap_or_default();
                        match candidates.len() {
                            0 => None,
                            1 => Some(candidates.into_iter().next().unwrap().1),
                            _ => {
                                let items: Vec<PickItem> = candidates
                                    .iter()
                                    .map(|(kind, path)| {
                                        let name = path.rsplit('/').next().unwrap_or(path);
                                        PickItem::new(path, &format!("{} · {}", kind.label(), name))
                                            .description(path)
                                    })
                                    .collect();
                                host::pick("Go to related Ember file", &items)?
                            }
                        }
                    }
                };
                if let Some(path) = target {
                    host::open_location(&path, 0, 0)?;
                }
                Ok(None)
            }
            _ => Err(Error::NotFound(id.into())),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        let mut changed: Vec<String> = Vec::new();
        for event in events {
            if let Event::FilesChanged(fc) = event {
                changed.extend(fc.created.iter().cloned());
                changed.extend(fc.modified.iter().cloned());
                changed.extend(fc.removed.iter().cloned());
            }
        }
        if changed.is_empty() {
            return;
        }
        self.invalidate_changed(&changed);
    }
}

impl EmberPlugin {
    fn clear_all_caches(&mut self) {
        self.docs.borrow_mut().clear();
        self.files.borrow_mut().clear();
        self.models.borrow_mut().clear();
        self.members.borrow_mut().clear();
        self.services.borrow_mut().take();
        self.deps.borrow_mut().take();
        self.addon_services.borrow_mut().take();
        self.translations.borrow_mut().take();
        self.css.borrow_mut().take();
        self.ember_project.borrow_mut().take();
    }

    /// Invalidates only the changed paths and the derived caches that depend on them.
    fn invalidate_changed(&mut self, changed: &[String]) {
        let root = host::invoking_project().and_then(|p| p.root().ok()).unwrap_or_default();
        let base = root.trim_end_matches('/');
        let abs = |c: &str| -> String {
            if c.starts_with('/') || base.is_empty() {
                c.to_owned()
            } else {
                format!("{base}/{c}")
            }
        };
        {
            let mut docs = self.docs.borrow_mut();
            let mut files = self.files.borrow_mut();
            let mut models = self.models.borrow_mut();
            for c in changed {
                let a = abs(c);
                docs.remove(c);
                docs.remove(&a);
                files.remove(c);
                files.remove(&a);
                models.remove(c);
                models.remove(&a);
            }
        }
        self.members.borrow_mut().clear();
        if changed.iter().any(|p| {
            p.contains("services/") || p.ends_with("service.js") || p.ends_with("service.ts")
        }) {
            self.services.borrow_mut().take();
            self.addon_services.borrow_mut().take();
        }
        if changed.iter().any(|p| p.ends_with("package.json") || p.ends_with("ember-cli-build.js")) {
            self.ember_project.borrow_mut().take();
        }
        if changed.iter().any(|p| p.ends_with("package.json") || p.contains("node_modules/")) {
            self.deps.borrow_mut().take();
            self.addon_services.borrow_mut().take();
        }
        if changed.iter().any(|p| {
            p.contains("translations/") && (p.ends_with(".yaml") || p.ends_with(".yml") || p.ends_with(".json"))
        }) {
            self.translations.borrow_mut().take();
        }
        if changed.iter().any(|p| p.ends_with(".css") || p.ends_with(".scss") || p.ends_with(".less")) {
            self.css.borrow_mut().take();
        }
    }
}

impl Providers for EmberPlugin {
    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        if !self.enabled(&doc.path) { return Vec::new(); }
        if let Some((name, _)) = self.class_ref(doc, at) {
            let project = self.host_project();
            return project
                .find_css_class(&name)
                .map(|(path, range)| vec![Location { path, range }])
                .unwrap_or_default();
        }
        if let Some(r) = self.translation_ref(doc, at) {
            let project = self.host_project();
            return project
                .find_translation(&r.key)
                .map(|(path, range)| vec![Location { path, range }])
                .unwrap_or_default();
        }
        let Some((model, body, r, project)) = self.lookup(doc, at) else { return Vec::new() };
        if r.key.is_empty() {
            return Vec::new();
        }
        let root = project.root.clone();
        ember::resolve_in_body(&model, &body, &r, &project, &root)
            .map(|resolved| vec![resolved.location])
            .unwrap_or_default()
    }

    fn completion(&mut self, doc: &Document, at: Position, _trigger: Option<&str>) -> Vec<CompletionItem> {
        if !self.enabled(&doc.path) { return Vec::new(); }
        if let Some((name, range)) = self.class_ref(doc, at) {
            let project = self.host_project();
            return project
                .all_css_classes()
                .into_iter()
                .filter(|candidate| candidate.starts_with(&name))
                .map(|candidate| {
                    let mut item = CompletionItem::new(&candidate, CompletionKind::Color);
                    item.replace = Some(range);
                    item.detail = Some("CSS class".into());
                    item
                })
                .collect();
        }
        if let Some(r) = self.translation_ref(doc, at) {
            let project = self.host_project();
            return project
                .all_translation_keys()
                .into_iter()
                .filter(|key| key.starts_with(&r.key))
                .map(|key| {
                    let mut item = CompletionItem::new(&key, CompletionKind::Value);
                    item.replace = Some(r.completion_range);
                    item.detail = Some("translation".into());
                    item
                })
                .collect();
        }
        let Some((model, body, r, project)) = self.lookup(doc, at) else { return Vec::new() };
        let root = project.root.clone();
        let members = ember::this_members_in_body(&model, &body, Some(&r), &project, &root);
        let want_action = r.kind == ThisRefKind::Send;
        let prefix = r.key.rsplit('.').next().unwrap_or("");

        let mut out = Vec::new();
        for member in members {
            if want_action && member.kind != MemberKind::Action {
                continue;
            }
            if !member.name.starts_with(prefix) {
                continue;
            }
            let mut item = CompletionItem::new(&member.name, completion_kind(member.kind));
            item.replace = Some(r.completion_range);
            item.detail = Some(match member.kind {
                MemberKind::Service => format!("service · {}", member.service_name.as_deref().unwrap_or("")),
                other => format!("{} · {}", other.label(), member.origin),
            });
            out.push(item);
        }
        out
    }
}

impl HoverProvider for EmberPlugin {
    fn hover(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        if !self.enabled(&doc.path) { return None; }
        if let Some((name, range)) = self.class_ref(doc, at) {
            let project = self.host_project();
            let (path, _) = project.find_css_class(&name)?;
            return Some(Hover::new(format!("**{}** · CSS class in `{}`", name, path)).range(range));
        }
        if let Some(r) = self.translation_ref(doc, at) {
            let project = self.host_project();
            let (path, _) = project.find_translation(&r.key)?;
            return Some(Hover::new(format!("**{}** · translation in `{}`", r.key, path)).range(r.range));
        }
        let (model, body, r, project) = self.lookup(doc, at)?;
        if r.key.is_empty() {
            return None;
        }
        let root = project.root.clone();
        let resolved = ember::resolve_in_body(&model, &body, &r, &project, &root)?;
        Some(Hover::new(resolved.detail).range(r.range))
    }
}

fn completion_kind(kind: MemberKind) -> CompletionKind {
    match kind {
        MemberKind::Method => CompletionKind::Method,
        MemberKind::Action => CompletionKind::Function,
        MemberKind::Service => CompletionKind::Reference,
        MemberKind::Property => CompletionKind::Property,
    }
}

impl DocumentIndexer for EmberPlugin {
    fn index(&mut self, doc: &IndexDocument) -> Edges {
        if !self.enabled(&doc.path) {
            return Edges { definitions: Vec::new(), references: Vec::new(), aliases: Vec::new(), markers: Vec::new() };
        }
        let (defs, refs) = ember::index_edges(&doc.path, &doc.text);
        Edges {
            definitions: defs.into_iter().map(|(key, range)| Anchor { key, range }).collect(),
            references: refs.into_iter().map(|(key, range)| Anchor { key, range }).collect(),
            aliases: Vec::new(),
            markers: Vec::new(),
        }
    }
}

impl LanguageFeatures for EmberPlugin {
    fn code_lenses(&mut self, doc: &Document) -> Vec<CodeLens> {
        if !self.enabled(&doc.path) { return Vec::new(); }
        self.host_project_for(Some(&doc.path))
            .related_files(&doc.path)
            .into_iter()
            .map(|(kind, path)| CodeLens {
                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                title: format!("Go to {}", kind.label()),
                command: "goto-related".to_owned(),
                argument: Some(path),
            })
            .collect()
    }
}

register_plugin!(EmberPlugin, providers, hover, indexing, language_features);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{FilesChanged, Range};

    /// A mock project with the Ember CLI root marker.
    fn ember_host(caps: &[&str]) -> MockHost {
        let host = MockHost::install().with_capabilities(caps);
        host.set_project_root(Some("/app"));
        host.add_file("ember-cli-build.js", "module.exports = {};\n");
        host
    }

    const SRC: &str = r#"import Component from '@ember/component';
export default Component.extend({
  title: 'Hello',
  actions: {
    save() {}
  },
  submit() {
    this.get('title');
    this.send('save');
    this.
  }
});
"#;

    fn caret(src: &str, needle: &str) -> Position {
        let at = src.find(needle).expect("needle");
        text::position(src, at + 1)
    }

    #[test]
    fn definition_and_hover_work_with_mock_host() {
        let host = ember_host(&["project.read"]);
        host.open_editor("/app/components/demo.js", "javascript", SRC, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();

        let at = caret(SRC, "this.get('title')");
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, "/app/components/demo.js");
        assert_eq!(locs[0].range.start.line, 2);

        let hover = plugin.hover(&doc, at).unwrap();
        assert!(hover.markdown.contains("property"), "{}", hover.markdown);

        let at = caret(SRC, "this.send('save')");
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs[0].range.start.line, 4);
    }

    #[test]
    fn completion_lists_this_members() {
        let host = ember_host(&["project.read"]);
        host.open_editor("/app/components/demo.js", "javascript", SRC, &[]);
        let doc = host.provider_document().unwrap();
        let at = caret(SRC, "this.get('title')");
        let items = EmberPlugin::default().completion(&doc, at, None);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["title"]);

        let at = text::position(SRC, SRC.find("this.\n").unwrap() + "this.".len());
        let items = EmberPlugin::default().completion(&doc, at, None);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"title"), "{labels:?}");
        assert!(labels.contains(&"submit"), "{labels:?}");
    }

    #[test]
    fn clear_cache_command() {
        let mut plugin = EmberPlugin::default();
        let host = MockHost::install();
        assert_eq!(plugin.run_command("clear-cache", &host.invocation(), None).unwrap().unwrap(), "Ember index cache cleared");
    }

    #[test]
    fn definition_follows_injected_service_member_with_mock_host() {
        let host = ember_host(&["project.read"]);
        host.add_file("app/services/api.js", "import Service from '@ember/service';\nexport default Service.extend({\n  fetchUser() {}\n});\n");
        let chain = "import Component from '@ember/component';\nexport default Component.extend({\n  api: service(),\n  run() { this.api.fetchUser(); }\n});\n";
        host.open_editor("/app/components/demo.js", "javascript", chain, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(chain, chain.find("this.api.fetchUser()").unwrap() + "this.api.".len() + 2);
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1, "service member should resolve");
        // MockHost::find_files joins root + project-relative key (`app/services/api.js`).
        assert_eq!(locs[0].path, "/app/app/services/api.js");
        assert_eq!(locs[0].range.start.line, 2);
        let hover = plugin.hover(&doc, at).unwrap();
        assert!(hover.markdown.contains("via `"), "{}", hover.markdown);
    }

    #[test]
    fn addon_service_reexport_resolves_into_node_modules() {
        let host = ember_host(&["project.read"]);
        host.add_file("app/services/api.js", "export { default } from 'my-addon/services/api';\n");
        host.add_file(
            "/app/node_modules/my-addon/addon/services/api.js",
            "import Service from '@ember/service';\nexport default Service.extend({\n  fetchUser() {}\n});\n",
        );
        let chain = "import Component from '@ember/component';\nexport default Component.extend({\n  api: service(),\n  run() { this.api.fetchUser(); }\n});\n";
        host.open_editor("/app/components/demo.js", "javascript", chain, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(chain, chain.find("this.api.fetchUser()").unwrap() + "this.api.".len() + 2);
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1, "addon service member should resolve");
        assert_eq!(locs[0].path, "/app/node_modules/my-addon/addon/services/api.js");
        assert_eq!(locs[0].range.start.line, 2);
    }

    #[test]
    fn addon_service_without_reexport_resolves_from_package_json_deps() {
        let host = ember_host(&["project.read"]);
        host.add_file(
            "/app/package.json",
            "{\"name\":\"my-app\",\"dependencies\":{\"other-addon\":\"1.0.0\",\"demo-addon\":\"1.0.0\"}}",
        );
        host.add_file(
            "/app/node_modules/demo-addon/addon/services/loading-indicator.js",
            "import Service from '@ember/service';\nexport default Service.extend({\n  hide() {}\n});\n",
        );
        let src = "import Service, { inject as service } from '@ember/service';\nexport default Service.extend({\n  loadingIndicator: service(),\n  showView: observer('isReady', function () {\n    this.loadingIndicator.hide();\n  })\n});\n";
        host.open_editor("/app/app/services/demo-service.js", "javascript", src, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let needle = "this.loadingIndicator.hide()";
        let at = text::position(src, src.find(needle).unwrap() + "this.loadingIndicator.".len() + 2);
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1, "addon service member should resolve");
        assert_eq!(locs[0].path, "/app/node_modules/demo-addon/addon/services/loading-indicator.js");
        assert_eq!(locs[0].range.start.line, 2);
    }

    #[test]
    fn files_changed_invalidates_caches() {
        let host = ember_host(&["project.read", "events"]);
        let mut plugin = EmberPlugin::default();
        plugin.files.borrow_mut().insert("/app/app/services/demo.js".into(), Some("old".into()));
        plugin.deps.borrow_mut().take();
        *plugin.addon_services.borrow_mut() = Some((
            "/app".into(),
            HashMap::from([("demo".into(), Some("/app/node_modules/demo-addon/addon/services/demo.js".into()))]),
        ));
        plugin.docs.borrow_mut().insert(
            "/app/app/services/demo.js".into(),
            (1, Rc::new(parse_model("/app/app/services/demo.js", "old"))),
        );
        let fc = FilesChanged {
            project: Some("/app".into()),
            generation: None,
            created: vec![],
            modified: vec!["/app/app/services/demo.js".into()],
            removed: vec![],
        };
        plugin.handle_events(&[Event::FilesChanged(fc)], &host.invocation());
        assert!(plugin.files.borrow().is_empty());
        assert!(plugin.docs.borrow().is_empty());
        assert!(plugin.addon_services.borrow().is_none());
    }

    #[test]
    fn invalidating_one_js_file_keeps_unrelated_caches() {
        let host = ember_host(&["project.read", "events"]);
        let mut plugin = EmberPlugin::default();
        plugin.files.borrow_mut().insert("/app/app/components/demo.js".into(), Some("old".into()));
        plugin.files.borrow_mut().insert("/app/translations/en.yaml".into(), Some("demo: hi".into()));
        *plugin.deps.borrow_mut() = Some(("/app".into(), Rc::new(vec!["demo-addon".into()]), "app".into()));
        *plugin.translations.borrow_mut() = Some((
            "/app".into(),
            Rc::new(vec![("/app/translations/en.yaml".into(), HashMap::from([(
                "demo".into(),
                Range::default(),
            )]))]),
        ));
        let fc = FilesChanged {
            project: Some("/app".into()),
            generation: None,
            created: vec![],
            modified: vec!["/app/app/components/demo.js".into()],
            removed: vec![],
        };
        plugin.handle_events(&[Event::FilesChanged(fc)], &host.invocation());
        assert!(!plugin.files.borrow().contains_key("/app/app/components/demo.js"));
        assert!(plugin.files.borrow().contains_key("/app/translations/en.yaml"));
        assert!(plugin.deps.borrow().is_some());
        assert!(plugin.translations.borrow().is_some());
    }

    #[test]
    fn addon_probe_cap_does_not_cache_incomplete_result() {
        let host = ember_host(&["project.read", "events"]);
        let svc = "/app/node_modules/zzz-addon/addon/services/demo.js";
        host.add_file(svc, "export default Service.extend({ doWork() {} });");
        let deps: Vec<String> = (0..200).map(|i| format!("\"addon-{i:03}\":\"1.0.0\"")).collect();
        host.add_file(
            "/app/package.json",
            &format!(
                "{{\"name\":\"app\",\"dependencies\":{{{}}},\"devDependencies\":{{\"zzz-addon\":\"1.0.0\"}}}}",
                deps.join(",")
            ),
        );
        let src = "export default Service.extend({\n  demo: service(),\n  run() { this.demo.doWork(); }\n});\n";
        host.open_editor("/app/app/services/host.js", "javascript", src, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(src, src.find("this.demo.doWork()").unwrap() + "this.demo.".len() + 2);

        let early = plugin.definition(&doc, at);
        assert!(early.iter().all(|l| l.path != svc), "should stop at probe cap");
        assert!(plugin.addon_services.borrow().is_none(), "aborted probe must not be cached");

        host.add_file("/app/package.json", "{\"name\":\"app\",\"dependencies\":{\"zzz-addon\":\"1.0.0\"}}");
        let fc = FilesChanged {
            project: Some("/app".into()),
            generation: None,
            created: vec![],
            modified: vec!["/app/package.json".into()],
            removed: vec![],
        };
        plugin.handle_events(&[Event::FilesChanged(fc)], &host.invocation());
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, svc);
    }

    #[test]
    fn template_this_navigates_to_backing_controller() {
        let host = ember_host(&["project.read"]);
        host.add_file(
            "app/controllers/demo.js",
            "import Controller from '@ember/controller';\nexport default Controller.extend({\n  title: 'Hello',\n  count: 0\n});\n",
        );
        let tpl = "<div>{{this.title}}</div>\n{{this.";
        host.open_editor("/app/app/templates/demo.hbs", "handlebars", tpl, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(tpl, tpl.find("{{this.title}}").unwrap() + "{{this.".len() + 1);
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, "/app/app/controllers/demo.js");
        assert_eq!(locs[0].range.start.line, 2);

        let at = text::position(tpl, tpl.rfind("{{this.").unwrap() + "{{this.".len());
        let items = plugin.completion(&doc, at, None);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"title"), "{labels:?}");
        assert!(labels.contains(&"count"), "{labels:?}");
    }

    #[test]
    fn translation_helper_resolves_to_yaml_with_mock_host() {
        let host = ember_host(&["project.read"]);
        host.add_file("/app/translations/en.yaml", "demo:\n  heading: Hello\n");
        let tpl = "<h1 @title={{t \"demo.heading\"}}>Hi</h1>\n";
        host.open_editor("/app/app/templates/demo/page.hbs", "handlebars", tpl, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(tpl, tpl.find("t \"demo.heading\"").unwrap() + "t \"".len() + 1);

        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, "/app/translations/en.yaml");
        assert_eq!(locs[0].range.start.line, 1);
        assert!(plugin.hover(&doc, at).unwrap().markdown.contains("translation"));

        let at = text::position(tpl, tpl.find("t \"demo.heading\"").unwrap() + "t \"".len());
        let items = plugin.completion(&doc, at, None);
        assert!(items.iter().any(|i| i.label == "demo.heading"), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
    }

    #[test]
    fn template_class_resolves_to_css_with_mock_host() {
        let host = ember_host(&["project.read"]);
        host.add_file("/app/app/styles/app.css", "body { margin: 0; }\n.demo-group {\n  color: red;\n}\n");
        let tpl = "<div class=\"demo-group contact-numbers\"></div>\n";
        host.open_editor("/app/app/templates/demo/page.hbs", "handlebars", tpl, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(tpl, tpl.find("demo-group").unwrap() + 2);
        let locs = plugin.definition(&doc, at);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].range.start.line, 1);
        assert!(plugin.hover(&doc, at).unwrap().markdown.contains("CSS class"));
    }

    #[test]
    fn features_are_disabled_outside_ember_projects() {
        let host = MockHost::install().with_capabilities(&["project.read", "events"]);
        host.set_project_root(Some("/app"));
        host.add_file("/app/app/controllers/demo.js", "export default Controller.extend({ title: 'Hi' });");
        host.add_file("/app/app/templates/demo.hbs", "{{this.title}}");
        let tpl = "<div>{{this.title}}</div>\n";
        host.open_editor("/app/app/templates/demo.hbs", "handlebars", tpl, &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();
        let at = text::position(tpl, tpl.find("this.title").unwrap() + 3);

        assert!(plugin.definition(&doc, at).is_empty());
        assert!(plugin.completion(&doc, at, None).is_empty());
        assert!(plugin.hover(&doc, at).is_none());
        assert!(plugin.code_lenses(&doc).is_empty());
        let index_doc = IndexDocument { path: doc.path.clone(), text: tpl.to_owned(), symbols: Vec::new() };
        let edges = plugin.index(&index_doc);
        assert!(edges.definitions.is_empty() && edges.references.is_empty());
        let ctx = host.invocation();
        plugin.run_command("goto-related", &ctx, None).unwrap();
        assert!(host.opened_locations().is_empty());
    }

    #[test]
    fn empty_range_is_not_used_as_a_selection() {
        assert_eq!(Range::default().start, Position::new(0, 0));
    }

    #[test]
    fn code_lenses_and_goto_related_navigate_to_siblings() {
        let host = ember_host(&["project.read", "events"]);
        host.add_file("app/controllers/demo.js", "export default Controller.extend({});");
        host.add_file("app/templates/demo.hbs", "{{this.title}}");
        host.open_editor("/app/app/routes/demo.js", "javascript", "export default Route.extend({});", &[]);
        let doc = host.provider_document().unwrap();
        let mut plugin = EmberPlugin::default();

        let lenses = plugin.code_lenses(&doc);
        assert_eq!(lenses.len(), 2);
        assert_eq!(lenses[0].title, "Go to Controller");
        assert_eq!(lenses[0].command, "goto-related");
        assert_eq!(lenses[0].argument.as_deref(), Some("/app/app/controllers/demo.js"));
        assert_eq!(lenses[1].title, "Go to Template");

        let ctx = host.invocation();
        plugin.run_command("goto-related", &ctx, Some("/app/app/templates/demo.hbs")).unwrap();
        assert_eq!(host.opened_locations(), vec![("/app/app/templates/demo.hbs".into(), 0, 0)]);
    }

    #[test]
    fn goto_related_without_argument_picks_a_sibling() {
        let host = ember_host(&["project.read", "events"]);
        host.add_file("app/controllers/demo.js", "export default Controller.extend({});");
        host.add_file("app/templates/demo.hbs", "{{this.title}}");
        host.open_editor("/app/app/routes/demo.js", "javascript", "export default Route.extend({});", &[]);
        let mut plugin = EmberPlugin::default();

        host.answer_next_prompt(Some(&["/app/app/controllers/demo.js"]));
        let ctx = host.invocation();
        plugin.run_command("goto-related", &ctx, None).unwrap();
        assert_eq!(host.opened_locations(), vec![("/app/app/controllers/demo.js".into(), 0, 0)]);
    }
}
