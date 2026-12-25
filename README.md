# Ember.js for OpenIDEA

为 OpenIDEA 提供 Ember.js 支持的插件，解决经典 Ember 项目中 `extend({...})` 里 **`this` / `this.get(...)` / `this.属性或方法` 无法 ⌘+点击跳转**的问题，并集成 [Ember Language Server (ELS)](https://github.com/ember-tooling/ember-language-server)。

插件由两部分组成：

1. **声明式贡献（无需写代码即可生效）**：新增 `handlebars`（`.hbs` / `.handlebars`）与 `glimmer`（`.gjs` / `.gts`）语言定义，并在 Ember 项目中给 `javascript`、`typescript`、`javascriptreact`、`typescriptreact`、`handlebars`、`glimmer` 挂载 `@ember-tooling/ember-language-server`（stdio），提供模板导航、服务/模型/路由/转换跳转与 `ember-template-lint` 诊断。
2. **Ember `this` 静态导航（`definition` / `completion` / `hover` provider）**：解析 `extend()` / `Mixin.create()` / `reopen()` 的对象字面量及原生 class 的 `@service` 字段与方法，解析 `this.get('x')`、`this.x`、`this.send('action')`、`get(this, 'x')` 与模板里的 `{{this.x}}` / `{{get this "x"}}`，并沿 mixin、嵌套对象字面量与服务注入继续解析（含 `this.api.fetchUser()`、`this.get('api').fetchUser()`），把动态 `this` 变成可跳转的符号。

## 为什么需要它

OpenIDEA 默认用通用 TypeScript 服务器（`vtsls`）处理 `.js` / `.ts`。在经典 Ember 中：

- `this` 是运行时绑定并由 mixin 合并的对象，TypeScript 看不到 `extend({...})` 之外挂到 `this` 上的属性；
- `this.get('foo')` 的实参是运行时字符串键，`tsserver` 只能把它当成 `string`，没有可跳转的符号；
- ELS 自身的 `definition` provider 只覆盖 `service('x')`、`belongsTo`/`hasMany`、`attr`、`transitionTo`、import 路径与 `.hbs` 模板，并不解析 `this.get('x')` 或任意 `this.x`。

因此本插件用轻量的 JS 词法/作用域分析补上这一环，同时用 ELS 补上 Ember 框架约定与模板支持。两者与 `vtsls` 的结果会合并，不会互相覆盖。

## 安装

### 1. 安装 Ember Language Server（可选但推荐）

```sh
npm i -g @ember-tooling/ember-language-server
# 或安装到项目：npm i -D @ember-tooling/ember-language-server
```

ELS 入口**必须带 `--stdio`**（否则默认使用 Node IPC，OpenIDEA 无法连接），插件已配置好 `ember-language-server --stdio`。未安装时 Ember `this` 导航仍可用，仅 ELS 的模板/约定功能不可用。

### 2. 构建并链接插件

```sh
cd openidea-ember
cargo test                            # 可选：运行单元测试
openidea-plugin build                 # 生成 dist/plugin.wasm 并校验清单
openidea-plugin link                  # 链接到当前 IDE 的插件目录
```

若本地有 OpenIDEA 源码且已构建 CLI，也可使用 `<openidea 目录>/target/debug/openidea-plugin build` 与 `link`。

打开 **设置 › 插件**，在「为开发而链接」下选中 **Ember.js**，点 **查看权限…** 并允许：

| 权限 | 风险 | 作用 |
| --- | --- | --- |
| `process:ember-language-server` | 高 | 启动 ELS（stdio）。拒绝后仍保留 `this` 导航 |
| `project.read` | 低 | 读取 `app/mixins`、`app/services` 以跨文件解析 mixin 与服务注入；拒绝后仅解析当前文件 |
| `events` | 低 | 在项目文件变化时自动使缓存失效，无需手动清缓存 |

修改代码后重新 `openidea-plugin build`，再在插件详情点 **从磁盘重新加载**（或运行 **重新加载插件**）。

## 使用

在经典 Ember 对象中把光标放在下面任意位置，按 **⌘B** 或 **⌘+鼠标左键**：

```js
import Component from '@ember/component';
import { computed } from '@ember/object';
import { inject as service } from '@ember/service';
import SharedMixin from 'my-app/mixins/shared';

export default Component.extend(SharedMixin, {
  title: 'Hello',
  api: service(),
  mailer: service('mail'),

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
    this.get('title');        // → title
    this.full();              // → full
    this.get('sharedProp');   // → app/mixins/shared.js 中的 sharedProp
    this.get('api');          // → app/services/api.js
    this.get('mailer');       // → app/services/mail.js（service('mail')）
    this.api.fetchUser();     // → app/services/api.js 中的 fetchUser()
    this.get('api').fetchUser(); // → 同上
    this.actions.refresh();   // → actions.refresh()
    get(this, 'title');       // → title（@ember/object 的 get 辅助函数）
  },
});
```

输入 `this.` 或 `this.get('` 时还会给出补全候选；悬停显示成员类型、来源或对应服务文件。

项目文件变化会自动使缓存失效；必要时也可运行 **查找操作**（⌘⇧A）中的 **Ember: Clear Index Cache** 手动清空。

### 支持的解析范围

| 写法 | 跳转目标 |
| --- | --- |
| `this.get('x')`、`this.getWithDefault('x', …)`、`set(this, 'x', …)` | 当前 `extend`/`create` 对象中的 `x` |
| `this.set('x', …)`、`this.toggleProperty('x')`、`this.notifyPropertyChange('x')` | 同上 |
| `this.x`、`this.x()` | 当前对象或 mixin 中的 `x`（含 computed 属性、方法、字段） |
| `this.send('x')`、`this.actions.x` | `actions: { x() {} }` 中的 `x` |
| `foo: service()` / `foo: service('bar')` / `foo: inject()` / `@service foo` / `@service('bar') foo;`（原生 class 字段） | `app/services/foo.js` 或 `app/services/bar.js`（找不到时跳回注入声明处）；原生 class 中的方法与字段同样可解析 |
| `this.foo.member` / `this.get('foo').member` / `get(this, 'foo').member` | 注入服务文件中的 `member`（含 mixin 中的成员），并在 `this.foo.` 后补全服务成员 |
| `this.get('translations.locale')` / `this.set('translations.locale', …)` / `get(this, 'translations.locale')` | 沿点分路径进入注入服务，跳到服务实现中的 `locale`（含 `app/services` 重导出跟随）；输入 `this.get('translations.')` 补全服务成员 |
| `Component.extend(MyMixin, { … })` 中的 `this.x` | 同文件 `const MyMixin = Mixin.create({…})` 或 `import MyMixin from '.../mixins/...'` 中的 `x`（含 `node_modules` 中的 addon mixin：`my-addon/mixins/foo`、`@scope/addon/mixins/foo`） |
| 由 addon 提供、在 `app/services/<name>.js` 中 `export { default } from 'my-addon/services/<name>'` 的服务 | 跟随重导出跳到 `node_modules/<pkg>/addon/services/<name>.js` 等实际实现文件 |
| 没有 `app/services` 重导出的 addon 服务（如 `loadingIndicator: service()` → `this.loadingIndicator.hide()`） | 按根 `package.json` 依赖探测 `node_modules/<pkg>/{addon,app,src,services}/services/<name>.js`，跳到服务实现成员 |
| `this.get('config.apiUrl')` 等嵌套对象字面量路径 | 当前对象中的 `config: { apiUrl: … }` 对应键；输入 `this.get('config.')` 补全嵌套键 |
| `.hbs` 模板中的 `{{this.foo}}`、`{{get this "foo"}}`、`{{this.api.fetchUser()}}` | 自动定位模板对应的 controller / route / component JS/TS，再解析其成员（含服务注入与点分路径）；`{{this.` 后给出补全 |

### ELS 启用条件

ELS 只在项目根含以下标记时启动，避免影响普通 JS/HTML 项目：

- `ember-cli-build.js`
- `package.json` 的 `devDependencies` / `dependencies` 含 `ember-source`
- `package.json` 的 `devDependencies` 含 `ember-cli`

可以在 **设置 › 语言和框架 › 语言服务器** 中按名称 `ember-language-server` 禁用它、改写命令或覆盖 `features`（例如只保留 `diagnostics`）。

## 已知限制

- 支持经典 `extend()` / `Mixin.create()` 与原生 class 的 `@service` 字段、普通字段和方法；其他 class 装饰器或继承链上的成员不解析。
- 不解析运行时动态生成的 mixin、字符串拼接的 key，也不做 Pods 布局与传统布局之间的类型转换。
- `node_modules` 被 IDE 的项目文件索引默认排除，因此插件不扫描 `node_modules` 全目录：addon mixin 按导入路径推导候选文件，addon 服务先查 `app/services/*` 及其 re-export，再按根 `package.json` 依赖做有上限（最多 200 个包 / 320 次探测）的候选路径探测并缓存；以链接方式安装在 `node_modules` 外部的包或非常规目录布局不在覆盖范围内。
- 为避免抢占通用 LSP 的 hover/格式化，ELS 的 `features` 未包含 `formatting`、`rename`、`implementation`、`inlay-hint`。
- 编辑器 provider 有约 50 ms 应答预算，插件对当前文档解析结果、跨文件内容和 service 文件列表做了内存缓存，并在剩余时间不足时提前结束 addon 探测；超大文件仍可能触发超时降级。

## 项目结构

```text
openidea-ember/
├── plugin.toml                 # 清单：能力、语言、语言服务器、providers、命令
├── languages/
│   ├── handlebars.toml         # .hbs / .handlebars 语言定义 + ELS
│   └── glimmer.toml            # .gjs / .gts 语言定义 + ELS
├── src/
│   ├── lib.rs                  # 插件入口：Providers / HoverProvider / 缓存 / 命令
│   └── ember.rs                # 纯函数实现：词法分析、作用域建模、this 引用解析（含单元测试）
├── dist/plugin.wasm            # openidea-plugin build 产物
└── Cargo.toml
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

SDK 依赖指向同级的 `../openidea/sdk/rust/openidea-plugin`；若把这个插件目录单独移动，请把 `Cargo.toml` 中的 `openidea-plugin` 改为发布版或对应 tag 的 git 依赖。
