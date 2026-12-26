[简体中文](README.md) | [English](README.en.md)

# Ember.js for OpenIDEA

Makes OpenIDEA truly understand Ember's `this`: in classic `extend({...})` objects, native classes and `.hbs` templates, `this` / `this.get('...')` / `this.service.method` can jump via **⌘B** or **⌘+click**, with completion and hover; you can also jump between a Route, Controller, Template and Component in one click. Integrates the [Ember Language Server (ELS)](https://github.com/ember-tooling/ember-language-server).

## What problem it solves

OpenIDEA handles JS/TS with the generic TypeScript server (`vtsls`), which cannot statically infer several Ember `this` patterns:

- `this` inside `extend({...})` is merged by mixins at runtime, so TypeScript cannot see inherited or injected properties;
- the argument of `this.get('foo')` is a runtime string key, not a navigable symbol reference;
- injected service members (`this.api.fetchUser()`), dotted paths (`this.get('i18nKey.locale')`) and template `{{this.foo}}` all need to be resolved using Ember conventions.

ELS covers templates, components, helpers, models, routes, transforms and `ember-template-lint`, but its `definition` provider does not resolve `this.get('...')` or arbitrary `this.x`. This plugin complements it with layered capabilities:

| Layer | Implementation | Purpose |
| --- | --- | --- |
| Declarative contributions | `plugin.toml` + `languages/*.toml` | Add `.hbs` / `.gjs` / `.gts` language definitions and mount ELS (stdio) in Ember projects |
| Ember static navigation | WASM `definition` / `completion` / `hover` providers | Resolve `this` references, actions, translation keys and CSS classes in `extend()` / native classes / `.hbs` |
| Related file navigation | WASM `code-lenses` + editor context menu + command | Jump between Route / Controller / Template / Component following Ember conventions |
| Project indexing | `documentIndexers` | Publish `definitions` / `references` anchors so **Find Usages**, Code Vision and "show usages from definition" work for dynamic `this` calls |

Each layer is merged with `vtsls` results by the IDE without overriding each other; all features activate only in Ember projects.

## Installation

### Option 1: Install a Release package (recommended)

Download the latest `yizems.openidea-emberjs-<version>.oiplugin` from [Releases](https://github.com/yizems/openidea-emberjs/releases), then open **Settings › Plugins → Install Plugin from Disk…** in OpenIDEA and grant permissions as prompted.

### Option 2: Build from source and link

```sh
cd openidea-emberjs
cargo test              # optional: unit tests
openidea-plugin build   # build dist/plugin.wasm and validate the manifest
openidea-plugin link    # link into the IDE plugins directory
```

Open **Settings › Plugins**, select **EmberJS** under linked plugins → **View Permissions…** and allow them. After editing source code, run `openidea-plugin build` again and click **Reload from Disk** (or run **Reload Plugin**).

### Permissions

| Permission | Risk | Purpose | Impact if declined |
| --- | --- | --- | --- |
| `process:ember-language-server` | High | Launch ELS (stdio) | Only ELS template/convention features are unavailable; `this` navigation still works |
| `project.read` | Low | Detect Ember project markers and read `app/mixins`, `app/services`, `package.json`, etc. | Cannot determine project type; all plugin features are disabled |
| `events` | Low | Listen to `files-changed` to clear caches automatically | Clear caches manually via **Ember: Clear Index Cache** |

### Install ELS (optional but recommended)

```sh
npm i -g @ember-tooling/ember-language-server
# or per project: npm i -D @ember-tooling/ember-language-server
```

The ELS entrypoint **must be started with `--stdio`** (the default is Node IPC, which the IDE cannot connect to); the plugin already configures `ember-language-server --stdio`.

## Usage examples

In a classic Ember object, place the caret at any position marked by a comment and press ⌘B / ⌘+click:

```js
import Component from '@ember/component';
import { computed } from '@ember/object';
import { inject as service } from '@ember/service';
import SharedMixin from 'my-app/mixins/shared';

export default Component.extend(SharedMixin, {
  title: 'Hello',
  api: service(),
  translations: service('messages'),
  config: { apiUrl: '/api', timeout: 100 },

  full: computed('title', function () {
    return this.get('title'); // → title: 'Hello'
  }),

  actions: {
    save() {},
    refresh() {
      this.send('save'); // → actions.save()
    },
  },

  run() {
    this.get('title');                  // → title
    this.full();                        // → full
    this.get('sharedProp');             // → sharedProp in app/mixins/shared.js
    this.get('config.apiUrl');          // → apiUrl in the config object
    this.get('api');                    // → app/services/api.js
    this.api.fetchUser();               // → fetchUser() in app/services/api.js
    this.get('api').fetchUser();        // → same as above
    this.get('translations.locale');    // → locale in the service implementation
    this.actions.refresh();             // → actions.refresh()
    get(this, 'title');                 // → title (the @ember/object get helper)
  },
});
```

Native classes work the same way:

```js
import Component from '@ember/component';
import { service } from '@ember/service';

export default class Demo extends Component {
  @service api;
  @service('messages') translations;
  title = 'Hello';

  run() {
    this.api.fetchUser();            // → fetchUser() in the service implementation
    this.get('translations.locale'); // → locale in the service implementation
    this.title;                      // → the title field
  }
}
```

In templates (`.hbs`):

```hbs
<div class="demo-group contact-numbers">{{this.title}}</div>
<button {{action "handleClick"}}>Run</button>
<h1 @title={{t "demo.heading"}}>Hello</h1>
{{#if (eq settings.locale 'XX')}}Visible{{/if}}
{{get this "api"}}
```

- `{{this.title}}`, `{{get this "api"}}`, `{{action "handleClick"}}` and bare paths like `settings.locale` → jump to the corresponding controller / route / component or service implementation;
- `{{t "demo.heading"}}` → jump to the key in `translations/*.yaml/.yml/.json`, with translation key completion;
- `class="demo-group contact-numbers"` → jump to `.demo-group` / `.contact-numbers` under `app/styles/` or `styles/`, with CSS class completion;
- Press ⌘B / ⌘+click at a definition to see all call sites (provided by the project indexer).

Typing `this.`, `this.get('`, `this.api.`, `this.get('config.')`, `{{this.`, `{{action "` or `{{t "` offers completion candidates; hover shows the member kind, origin or target file.

## Supported resolution

| Syntax | Jump target |
| --- | --- |
| `this.get('x')`, `this.getWithDefault('x', …)`, `set(this, 'x', …)`, `this.set('x', …)`, `this.toggleProperty('x')`, `this.notifyPropertyChange('x')` | `x` in the current `extend`/`create` object or class |
| `this.x`, `this.x()` | Property, computed property, method or field in the current object or mixin |
| `this.send('x')`, `this.actions.x` | `x` in `actions: { x() {} }` |
| `foo: service()` / `foo: service('bar')` / `foo: inject()` / `@service foo` / `@service('bar') foo;` | `app/services/foo.js` or `app/services/bar.js` (falls back to the injection declaration when not found); fields and methods on native classes resolve too |
| `this.foo.member`, `this.get('foo').member`, `get(this, 'foo').member` | `member` in the injected service file (including members from the service's own mixins), with service member completion after `this.foo.` |
| `this.get('foo.bar')`, `this.set('foo.bar', …)`, `get(this, 'foo.bar')` | Follows dotted paths into injected services to `bar` (including following re-exports in `app/services/*`); `this.get('foo.')` completes service members |
| `this.get('config.apiUrl')` and other nested object literal paths | The matching key in `config: { apiUrl: … }` in the current object; `this.get('config.')` completes nested keys |
| `this.x` inside `Component.extend(MyMixin, { … })` | `x` from same-file `const MyMixin = Mixin.create({…})` or `import MyMixin from '.../mixins/...'`, including addon mixins in `node_modules` (`my-addon/mixins/foo`, `@scope/addon/mixins/foo`) |
| Addon-provided services (`app/services/<name>.js` has `export { default } from 'my-addon/services/<name>'`) | Follows the re-export to implementation files such as `node_modules/<pkg>/addon/services/<name>.js` |
| Addon services without an `app/services` re-export | Probes `node_modules/<pkg>/{addon,app,src,services}/services/<name>.js` based on root `package.json` dependencies, then jumps to implementation members |
| `{{this.foo}}`, `{{get this "foo"}}`, `{{this.api.fetchUser()}}` in `.hbs` templates | Locates the corresponding controller / route / component JS/TS file and resolves its members; `{{this.` offers completion |
| Bare paths in `{{action "save"}}` / `{{#if (eq foo.bar 'x')}}` | Action names jump to `actions: { save() {} }`; bare paths like `foo.bar` jump to the property or injected service member |
| `{{t "demo.heading"}}` | Jumps to the nested translation key in YAML/JSON under `translations/` or `app/translations/`, preferring the English locale; supports completion |
| `class="demo-group contact-numbers"` and `class={{if cond "demo-group"}}` | Jumps to the `.demo-group` definition in CSS/SCSS/LESS under `app/styles/` or `styles/`; supports completion |
| ⌘B / ⌘+click at a definition | Lists all call sites via definition/reference anchors published by `documentIndexers` (Find Usages / Code Vision) |

### Template-to-JS/TS mapping

- `app/templates/components/<name>.hbs` → `app/components/<name>.js`, `<name>/component.js`
- `app/templates/<route>.hbs` → `app/controllers/<route>.js`, `app/routes/<route>.js`, `app/components/<route>.js`
- `app/components/<name>.hbs` (colocated) → `app/components/<name>.js`
- Pods layout `<dir>/template.hbs` → `<dir>/controller.js`, `<dir>/component.js`, `<dir>/route.js`

## Navigating between Route / Controller / Template

In `.js` / `.ts` / `.gjs` / `.gts` / `.hbs` files, any of these three entry points jumps to related files (only existing sibling files are listed):

- **CodeLens on the first line**: `Go to Route` / `Go to Controller` / `Go to Template` / `Go to Component` links at the top of the file, click to jump;
- **Editor context menu**: `Ember: Go to Related File`; opens directly when there is one candidate, or shows a picker when there are several;
- **Find Action (⌘⇧A)**: `Ember: Go to Related File`.

Supports classic `app/` / `addon/` trees (including nested routes such as `app/routes/posts/detail.js` ↔ `app/controllers/posts/detail.js` ↔ `app/templates/posts/detail.hbs`), colocated components and Pods layout (`<dir>/route.js`, `controller.js`, `template.hbs`).

### Ember project activation

The whole plugin (providers, indexer, context menu, CodeLens, ELS) activates only in Ember projects, detected when the project root contains any of:

- `ember-cli-build.js`
- `package.json` `dependencies` / `devDependencies` containing `ember-source`
- `package.json` `devDependencies` containing `ember-cli`

The context menu additionally requires `ember-cli-build.js` at the project root. You can disable, rewrite the command of, or override `features` (for example keeping only `diagnostics`) for `ember-language-server` under **Settings › Languages and Frameworks › Language Servers**.

## Caching and performance

- The current document, cross-file parsed models, expanded member lists, parsed translation and CSS indexes, service path list and addon probe results are cached in the plugin instance memory and invalidated precisely by changed paths;
- Project file changes automatically invalidate related caches via `files-changed`; you can also clear them manually with **Ember: Clear Index Cache** in Find Action (⌘⇧A);
- Editor providers have a ~50 ms response budget; addon probing aborts when it hits the probe cap or ~20 ms elapsed, and incomplete results are not cached.

## Known limitations

- Supports classic `extend()` / `Mixin.create()` and native class `@service` fields, plain fields and methods; other class decorators and members from inheritance chains are not resolved.
- Does not resolve runtime-generated mixins or string-concatenated keys, and does not convert types between Pods and classic layouts.
- `node_modules` is excluded from the IDE's project file index, so the plugin does not scan the whole directory: addon mixins probe candidate files derived from the import path, and addon services check `app/services/*` and its re-exports first, then probe capped candidate paths based on root `package.json` dependencies (at most 200 packages / 320 probes) and cache the results; packages linked outside `node_modules` or unusual directory layouts are out of scope.
- To avoid overriding generic LSP hover/formatting, ELS `features` excludes `formatting`, `rename`, `implementation` and `inlay-hint`.
- Editor providers have a ~50 ms response budget; addon probing aborts when it hits the probe cap or ~20 ms elapsed, and incomplete results are not cached.
- Document indexing only processes `app/`, `addon/`, `tests/`, `translations/`, `app/styles/`, `styles/` and addon service files in `node_modules`; files larger than 256 KiB or with very high symbol density (such as minified artifacts) are skipped to stay within the host CPU budget.
- Translation files support YAML/JSON; translation dictionaries defined in `.js` are not parsed yet.

## Project structure

```text
openidea-emberjs/
├── plugin.toml                 # Manifest: capabilities, languages, language server, providers, menus, commands
├── icons/
│   └── ember.svg               # Plugin marketplace and settings icon
├── languages/
│   ├── handlebars.toml         # .hbs / .handlebars language definition + ELS
│   └── glimmer.toml            # .gjs / .gts language definition + ELS
├── src/
│   ├── lib.rs                  # Plugin entry: Providers / Hover / CodeLens / cache invalidation / commands
│   └── ember.rs                # Pure functions: lexer, scope modeling, this and template resolution (with unit tests)
├── dist/plugin.wasm            # openidea-plugin build output
├── Cargo.toml
├── README.md
└── README.en.md
```

## Development

```sh
cargo test                      # SDK MockHost-based unit tests, no IDE needed
openidea-plugin check           # validate the manifest and WASM component against install rules
openidea-plugin build           # build dist/plugin.wasm and run check automatically
openidea-plugin link            # link into the IDE plugins directory

# When distributing, keep local usernames and paths out of WASM panic/debug strings:
RUSTFLAGS="--remap-path-prefix=$HOME=~" openidea-plugin build
```

The `openidea-plugin` dependency in `Cargo.toml` points to a sibling `../openidea/sdk/rust/openidea-plugin`; if you move this directory elsewhere, switch it to a released version or a git dependency for the matching tag.
