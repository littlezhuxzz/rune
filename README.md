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

## HarmonyOS NEXT 编译排查：启动白屏（`aws-lc-sys` 符号缺失）

在 HarmonyOS 原生环境（Harmonybrew 等）编译依赖 `aws-lc-sys` 的下游应用（如 Darkline、OpenCode）时，若错误地覆盖了 `CC=clang`、`CXX=clang++`、`AR=llvm-ar`，会触发 `aws-lc-sys` 的 CMake 缓存重配问题（`CMAKE_C_COMPILER` / `CMAKE_ASM_COMPILER` 与 `ohos.toolchain.cmake` 缓存不一致），导致 ARM64 `.S` 汇编目标文件未被编入 `libaws_lc_*_crypto.a`。编译本身仍可能成功，但真机启动时 `MUSL-LDSO` 加载 `librune_app.so` 会失败并导致窗口白屏：

```text
MUSL-LDSO: relocating failed: symbol not found. dso=.../librune_app.so s=aws_lc_0_47_0_ChaCha20_ctr32_neon
MMG: key:default/entry First: failed Error relocating .../librune_app.so: aws_lc_0_47_0_ChaCha20_ctr32_neon: symbol not found.
ArkCompiler: [ecmascript] export objects of native so is undefined, so name is @normalized:Y&&&libentry.so&
```

**正确构建方式**：

- 设置 `OHOS_SDK_NATIVE`（或 `OHOS_NDK_HOME`），**不要**在命令行或环境中全局覆盖 `CC`、`CXX`、`AR`（linker 通过 `.cargo/config.toml` 配置即可）：

  ```sh
  export OHOS_SDK_NATIVE=/data/service/hnp/hmos-clt.org/hmos-clt_1.0.0/sdk/default/openharmony/native
  cargo build -p <app-ohos> --lib --profile <profile> --target aarch64-unknown-linux-ohos
  ```

- 如果已经触发过该问题，先删除损坏的 `aws-lc-sys` 构建缓存再重新编译：

  ```sh
  rm -rf target/aarch64-unknown-linux-ohos/<profile>/build/aws-lc-sys/*
  ```

- 打包 HAP 前，务必校验 `.so` 没有未定义的 `aws_lc` 符号，且 `DT_NEEDED` 仅包含 OHOS 系统库：

  ```sh
  llvm-readelf -sW --dyn-syms target/aarch64-unknown-linux-ohos/<profile>/librune_app.so | awk '$7 == "UND" && $8 ~ /aws_lc/'
  llvm-readelf -d target/aarch64-unknown-linux-ohos/<profile>/librune_app.so | grep -E 'NEEDED|SONAME|RUNPATH|RPATH'
  ```

  第一条命令输出必须为空。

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
