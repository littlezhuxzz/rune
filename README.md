# Rune（HarmonyOS NEXT / OpenHarmony 适配版）

本仓库基于 [gqf2008/rune](https://github.com/gqf2008/rune) Fork（原始上游项目：[anomalyco/rune](https://github.com/anomalyco/rune)），是一个使用 Rust 编写的原生 GPU 渲染 UI 框架，支持 macOS、Windows、Linux、iOS、Android、Web 以及 **HarmonyOS NEXT / OpenHarmony**。

本 Fork 主要用于维护和集成鸿蒙原生应用适配及渲染性能优化，并作为以下下游项目的底层 UI 依赖：

- [littlezhuxzz/darkline](https://github.com/littlezhuxzz/darkline)（HarmonyOS 原生 PDF 阅读与编辑工具）
- [littlezhuxzz/opencode](https://github.com/littlezhuxzz/opencode)（HarmonyOS 原生 AI 编程客户端）

<p align="center">
  <img src="demo/opencode/dark.png" alt="OpenCode" width="49%">
  <img src="demo/kit/diff-split-dark.png" alt="分栏 Diff 组件" width="49%">
</p>
<p align="center">
  <img src="demo/fx/liquid-metal.png" alt="液态金属效果" width="49%">
  <img src="demo/settings-dark.png" alt="设置窗口" width="49%">
</p>

## 本 Fork 主要改动

- **OpenHarmony / HarmonyOS NEXT 适配**：继承并同步 `gqf2008/rune` 的鸿蒙宿主、表面渲染、输入法（IME）、字体、定时器唤醒、OHAudio 音频采集与播放、麦克风权限桥接及 RuneCord 语音/SIP 能力。
- **绘制与阴影性能优化**：
  - 裁剪掉未触及的圆角裁剪路径（rounded clip corner pruning），并将相关逻辑拆分至 `content/rounded_clip.rs`。
  - 恢复并改进阴影分带绘制（8-strip rounded shadow bands），保护连续 flush 时的圆角半径提升逻辑。
  - 更新相关单元测试以覆盖 8 带圆角阴影行为。

## 在项目中引入

```toml
[dependencies]
rune = { git = "https://github.com/littlezhuxzz/rune", rev = "<commit-rev>" }
```

如果下游工作区原本依赖 `https://github.com/anomalyco/rune`，可以在 `Cargo.toml` 中通过 `[patch]` 统一指向本 Fork：

```toml
[patch."https://github.com/anomalyco/rune"]
rune = { git = "https://github.com/littlezhuxzz/rune", rev = "<commit-rev>" }
rune-core = { git = "https://github.com/littlezhuxzz/rune", rev = "<commit-rev>" }
rune-kit = { git = "https://github.com/littlezhuxzz/rune", rev = "<commit-rev>" }
# 其他同仓库 crate 需使用相同的 git URL 与 rev
```

> **提示**：Rune 目前仍处于 pre-release 阶段。所有来自同一仓库的 Rune crate 必须使用相同的 URL 和 `rev`。

## 快速示例

```rust
fn view(s: &State, _: &mut Cx<State>) -> El {
    let t = tok::theme(true);
    let label = text(if s.on { "灯已开启" } else { "灯已关闭" })
        .font(type_::TITLE).color(t.text);
    let knob = el().key("knob").size(18.0, 18.0).radius(9.0).fill(t.knob)
        .absolute(if s.on { 18.0 } else { 2.0 }, 2.0);
    let switch = el().key("switch").role("switch").label("开关").checked(s.on)
        .focusable(true).size(38.0, 22.0).radius(11.0)
        .fill(if s.on { tok::accent(0, true) } else { t.control_off })
        .motion(motion::SNAPPY)
        .on_press(|s: &mut State| s.on = !s.on)
        .child(knob);
    col().w_full().h_full().center().gap(16.0).fill(t.bg).child(label).child(switch)
}
```

## 跨平台构建与 CLI

安装 `rune` CLI（位于 `crates/rune-cli`）：

```sh
cargo install --git https://github.com/littlezhuxzz/rune --rev <commit-rev> rune-cli
rune new my-app
cd my-app
rune dev
rune bundle
```

在 Windows 上使用 MSVC 工具链时仅需 Visual Studio C++ 构建工具；若使用 GNU 工具链，请额外安装 MSYS2 的 `mingw-w64-ucrt-x86_64-binutils` 并将其加入 `PATH`。

## 文档与资源

- [核心文档](crates/rune/README.md)
- [从 React 迁移](REACT.md)
- [从 Electron 迁移](ELECTRON.md)
- [CLI 文档](crates/rune-cli/README.md)
- [组件库文档](crates/rune-kit/README.md)
- [示例索引](examples/README.md)
- [更新日志](CHANGELOG.md)

## 致谢与协议

- 原始上游项目：[anomalyco/rune](https://github.com/anomalyco/rune)
- 鸿蒙适配上游：[gqf2008/rune](https://github.com/gqf2008/rune)
- 本仓库遵循 [MIT License](LICENSE)（© Anomaly），第三方资产声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
