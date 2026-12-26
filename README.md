[简体中文](README.md) | [English](README.en.md)

# Ember.js for OpenIDEA

让 OpenIDEA 真正理解 Ember 的 `this`：在经典 `extend({...})`、原生 class 和 `.hbs` 模板里，`this` / `this.get('...')` / `this.服务.方法` 都能通过 **⌘B** 或 **⌘+鼠标左键** 跳转，并支持补全与悬停；在 Route / Controller / Template / Component 之间也可一键跳转到对应文件。同时集成 [Ember Language Server (ELS)](https://github.com/ember-tooling/ember-language-server)。

## 它解决什么问题

OpenIDEA 的 JS/TS 默认由通用 TypeScript 服务器（`vtsls`）处理，而 Ember 的 `this` 有几个它无法静态推导的地方：

- `extend({...})` 里的 `this` 在运行时由 mixin 合并，TS 看不到继承/注入的属性；
- `this.get('foo')` 的实参是运行时字符串键，不是可跳转的符号引用；
- 注入服务的成员（`this.api.fetchUser()`）、点分路径（`this.get('i18nKey.locale')`）和模板里的 `{{this.foo}}` 都需要按 Ember 约定解析。

ELS 补上了模板、组件、helper、model、route、transform 和 `ember-template-lint`，但它的 `definition` provider 并不解析 `this.get('...')` 或任意 `this.x`。本插件用两层能力互补：

| 层 | 实现 | 作用 |
| --- | --- | --- |
| 声明式贡献 | `plugin.toml` + `languages/*.toml` | 新增 `.hbs` / `.gjs` / `.gts` 语言定义，并在 Ember 项目中挂载 ELS（stdio） |
| Ember 静态导航 | WASM `definition` / `completion` / `hover` provider | 解析 `extend()` / 原生 class / `.hbs` 中的 `this` 引用、action、翻译 key 与 CSS class |
| 相关文件跳转 | WASM `code-lenses` + 编辑器右键菜单 + 命令 | 在 Route / Controller / Template / Component 之间按 Ember 约定跳转 |
| 项目索引 | `documentIndexers` | 发布 `definitions` / `references` 锚点，使 **Find Usages**、Code Vision 与「从定义点回调用处」对动态 `this` 调用生效 |

各层与 `vtsls` 的结果由 IDE 合并，不会互相覆盖；所有功能仅在 Ember 工程中启用。

## 安装

### 方式一：安装 Release 包（推荐）

从 [Releases](https://github.com/yizems/openidea-emberjs/releases) 下载最新的 `yizems.openidea-emberjs-<version>.oiplugin`，在 OpenIDEA 打开 **设置 › 插件 → 从磁盘安装插件…**，然后按提示授权。

### 方式二：源码构建并链接

```sh
cd openidea-emberjs
cargo test              # 可选：单元测试
openidea-plugin build   # 生成 dist/plugin.wasm 并校验清单
openidea-plugin link    # 链接到 IDE 插件目录
```

打开 **设置 › 插件**，在「为开发而链接」下选中 **Ember.js** → **查看权限…** 并允许。修改源码后重新 `openidea-plugin build`，再点 **从磁盘重新加载**（或运行 **重新加载插件**）。

### 权限

| 权限 | 风险 | 用途 | 拒绝后的影响 |
| --- | --- | --- | --- |
| `process:ember-language-server` | 高 | 启动 ELS（stdio） | 仅 ELS 的模板/约定功能不可用，`this` 导航仍可用 |
| `project.read` | 低 | 判定 Ember 工程标记，并读取 `app/mixins`、`app/services`、`package.json` 等 | 无法判定工程类型，插件所有功能停用 |
| `events` | 低 | 监听 `files-changed` 自动清缓存 | 需手动运行 **Ember: Clear Index Cache** |

### 安装 ELS（可选但推荐）

```sh
npm i -g @ember-tooling/ember-language-server
# 或安装到项目：npm i -D @ember-tooling/ember-language-server
```

ELS 入口**必须带 `--stdio`**（默认是 Node IPC，IDE 连不上），插件已配好 `ember-language-server --stdio`。

## 使用示例

在经典 Ember 对象里，光标放到任意注释标注的位置按 ⌘B / ⌘+点击：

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
    this.get('sharedProp');             // → app/mixins/shared.js 中的 sharedProp
    this.get('config.apiUrl');          // → config 对象里的 apiUrl
    this.get('api');                    // → app/services/api.js
    this.api.fetchUser();               // → app/services/api.js 中的 fetchUser()
    this.get('api').fetchUser();        // → 同上
    this.get('translations.locale');    // → 服务实现中的 locale
    this.actions.refresh();             // → actions.refresh()
    get(this, 'title');                 // → title（@ember/object 的 get 辅助函数）
  },
});
```

原生 class 同样支持：

```js
import Component from '@ember/component';
import { service } from '@ember/service';

export default class Demo extends Component {
  @service api;
  @service('messages') translations;
  title = 'Hello';

  run() {
    this.api.fetchUser();            // → 服务实现中的 fetchUser()
    this.get('translations.locale'); // → 服务实现中的 locale
    this.title;                      // → title 字段
  }
}
```

模板（`.hbs`）中：

```hbs
<div class="demo-group contact-numbers">{{this.title}}</div>
<button {{action "handleClick"}}>Run</button>
<h1 @title={{t "demo.heading"}}>Hello</h1>
{{#if (eq settings.locale 'XX')}}Visible{{/if}}
{{get this "api"}}
```

- `{{this.title}}`、`{{get this "api"}}`、`{{action "handleClick"}}`、裸属性 `settings.locale` → 跳到对应 controller / route / component 或服务实现；
- `{{t "demo.heading"}}` → 跳到 `translations/*.yaml/.yml/.json` 中的键，并补全翻译 key；
- `class="demo-group contact-numbers"` → 跳到 `app/styles/`、`styles/` 下的 `.demo-group` / `.contact-numbers`，并补全 CSS class；
- 在定义处按 ⌘B / ⌘+点击可查看所有调用处（由项目索引提供）。

输入 `this.`、`this.get('`、`this.api.`、`this.get('config.')`、`{{this.`、`{{action "` 或 `{{t "` 时会自动给出补全候选；悬停显示成员类型、来源或对应文件。

## 支持的解析范围

| 写法 | 跳转目标 |
| --- | --- |
| `this.get('x')`、`this.getWithDefault('x', …)`、`set(this, 'x', …)`、`this.set('x', …)`、`this.toggleProperty('x')`、`this.notifyPropertyChange('x')` | 当前 `extend`/`create` 对象或 class 中的 `x` |
| `this.x`、`this.x()` | 当前对象或 mixin 中的属性、computed、方法、字段 |
| `this.send('x')`、`this.actions.x` | `actions: { x() {} }` 中的 `x` |
| `foo: service()` / `foo: service('bar')` / `foo: inject()` / `@service foo` / `@service('bar') foo;` | `app/services/foo.js` 或 `app/services/bar.js`（找不到时跳回注入声明处）；原生 class 的字段与方法同样可解析 |
| `this.foo.member`、`this.get('foo').member`、`get(this, 'foo').member` | 注入服务文件中的 `member`（含服务自身 mixin 中的成员），并在 `this.foo.` 后补全服务成员 |
| `this.get('foo.bar')`、`this.set('foo.bar', …)`、`get(this, 'foo.bar')` | 沿点分路径进入注入服务，跳到 `bar`（含 `app/services/*` 的重导出跟随）；`this.get('foo.')` 补全服务成员 |
| `this.get('config.apiUrl')` 等嵌套对象字面量路径 | 当前对象中的 `config: { apiUrl: … }` 对应键；`this.get('config.')` 补全嵌套键 |
| `Component.extend(MyMixin, { … })` 中的 `this.x` | 同文件 `const MyMixin = Mixin.create({…})` 或 `import MyMixin from '.../mixins/...'` 中的 `x`，包含 `node_modules` 里的 addon mixin（`my-addon/mixins/foo`、`@scope/addon/mixins/foo`） |
| addon 提供的服务（`app/services/<name>.js` 有 `export { default } from 'my-addon/services/<name>'`） | 跟随重导出跳到 `node_modules/<pkg>/addon/services/<name>.js` 等实现文件 |
| 没有 `app/services` 重导出的 addon 服务 | 按根 `package.json` 依赖探测 `node_modules/<pkg>/{addon,app,src,services}/services/<name>.js`，跳到服务实现成员 |
| `.hbs` 模板中的 `{{this.foo}}`、`{{get this "foo"}}`、`{{this.api.fetchUser()}}` | 自动定位模板对应的 controller / route / component JS/TS，再解析其成员；`{{this.` 后给出补全 |
| `{{action "save"}}` / `{{#if (eq foo.bar 'x')}}` 等裸路径 | action 名跳到 `actions: { save() {} }`；裸路径 `foo.bar` 跳到对应属性或注入服务成员 |
| `{{t "demo.heading"}}` | 跳到 `translations/` 或 `app/translations/` 下 YAML/JSON 的嵌套翻译键，优先英文 locale；支持补全 |
| `class="demo-group contact-numbers"` 与 `class={{if cond "demo-group"}}` | 跳到 `app/styles/`、`styles/` 下 CSS/SCSS/LESS 的 `.demo-group` 定义；支持补全 |
| 在定义处按 ⌘B / ⌘+点击 | 通过 `documentIndexers` 发布的定义/引用锚点列出所有调用处（Find Usages / Code Vision） |

### 模板到 JS/TS 的对应规则

- `app/templates/components/<name>.hbs` → `app/components/<name>.js`、`<name>/component.js`
- `app/templates/<route>.hbs` → `app/controllers/<route>.js`、`app/routes/<route>.js`、`app/components/<route>.js`
- `app/components/<name>.hbs`（colocated）→ `app/components/<name>.js`
- Pods 布局 `<dir>/template.hbs` → `<dir>/controller.js`、`<dir>/component.js`、`<dir>/route.js`

## 在 Route / Controller / Template 之间跳转

在 `.js` / `.ts` / `.gjs` / `.gts` / `.hbs` 文件里，以下三种方式都能跳到对应的其他文件（只列出实际存在的同族文件）：

- **首行 CodeLens**：文件顶部显示 `Go to Route` / `Go to Controller` / `Go to Template` / `Go to Component` 链接，点击直达；
- **编辑区右键菜单**：`Ember: Go to Related File`，唯一候选直接打开，多个候选弹出选择列表；
- **查找操作（⌘⇧A）**：`Ember: Go to Related File`。

支持经典 `app/` / `addon/` 目录（含嵌套路由，如 `app/routes/posts/detail.js` ↔ `app/controllers/posts/detail.js` ↔ `app/templates/posts/detail.hbs`）、colocated 组件与 Pods 布局（`<dir>/route.js`、`controller.js`、`template.hbs`）。

### Ember 工程启用条件

整个插件（providers、索引、右键菜单、CodeLens、ELS）仅在 Ember 工程中启用，判定条件是项目根含以下任一标记：

- `ember-cli-build.js`
- `package.json` 的 `dependencies` / `devDependencies` 含 `ember-source`
- `package.json` 的 `devDependencies` 含 `ember-cli`

右键菜单额外要求根目录存在 `ember-cli-build.js`。可以在 **设置 › 语言和框架 › 语言服务器** 中按名称 `ember-language-server` 禁用、改写命令或覆盖 `features`（例如只保留 `diagnostics`）。

## 缓存与性能

- 当前文档、跨文件解析模型、展开后的成员列表、翻译与 CSS 的解析索引、service 路径列表与 addon 探测结果都缓存在插件实例内存中，并按变更路径精确失效；
- 项目文件变化由 `files-changed` 事件自动使相关缓存失效，也可通过 **查找操作**（⌘⇧A）中的 **Ember: Clear Index Cache** 手动清空；
- 编辑器 provider 有约 50 ms 应答预算，addon 探测在达到次数上限或耗时约 20 ms 时会提前退出，且不缓存未完成结果。

## 已知限制

- 支持经典 `extend()` / `Mixin.create()` 与原生 class 的 `@service` 字段、普通字段和方法；其他 class 装饰器与继承链上的成员不解析。
- 不解析运行时动态生成的 mixin、字符串拼接的 key，也不做 Pods 与传统布局之间的类型转换。
- `node_modules` 被 IDE 的项目文件索引默认排除，因此插件不扫描整个目录：addon mixin 按导入路径推导候选文件，addon 服务先查 `app/services/*` 及其 re-export，再按根 `package.json` 依赖做有上限（最多 200 个包 / 320 次探测）的候选路径探测并缓存；链接到 `node_modules` 之外的包或非常规目录布局不在覆盖范围内。
- 为避免抢占通用 LSP 的 hover/格式化，ELS 的 `features` 未包含 `formatting`、`rename`、`implementation`、`inlay-hint`。
- 编辑器 provider 有约 50 ms 应答预算，addon 探测在达到次数上限或耗时约 20 ms 时会提前退出，且不缓存未完成结果。
- 文档索引只处理 `app/`、`addon/`、`tests/`、`translations/`、`app/styles/`、`styles/` 以及 `node_modules` 中的 addon 服务文件；超过 256 KiB 或符号密度过高的文件（如压缩产物）会被跳过，以避免超出宿主 CPU 预算。
- 翻译文件支持 YAML/JSON；以 `.js` 定义的翻译字典暂不解析。

## 项目结构

```text
openidea-emberjs/
├── plugin.toml                 # 清单：能力、语言、语言服务器、providers、菜单、命令
├── icons/
│   └── ember.svg               # 插件市场与设置页图标
├── languages/
│   ├── handlebars.toml         # .hbs / .handlebars 语言定义 + ELS
│   └── glimmer.toml            # .gjs / .gts 语言定义 + ELS
├── src/
│   ├── lib.rs                  # 插件入口：Providers / Hover / CodeLens / 事件清缓存 / 命令
│   └── ember.rs                # 纯函数实现：词法分析、作用域建模、this 与模板解析（含单元测试）
├── dist/plugin.wasm            # openidea-plugin build 产物
├── Cargo.toml
├── README.md
└── README.en.md
```

## 开发

```sh
cargo test                      # 基于 SDK MockHost 的单元测试，无需启动 IDE
openidea-plugin check           # 按安装规则校验清单与 WASM 组件
openidea-plugin build           # 构建 dist/plugin.wasm 并自动 check
openidea-plugin link            # 链接到 IDE 插件目录

# 对外分发时避免 WASM 的 panic/调试信息包含本机用户名与路径：
RUSTFLAGS="--remap-path-prefix=$HOME=~" openidea-plugin build
```

`Cargo.toml` 中的 `openidea-plugin` 依赖指向同级的 `../openidea/sdk/rust/openidea-plugin`；若把本目录单独移出，请改为发布版或对应 tag 的 git 依赖。
