# fans

用 Rust 实现的 macOS 风扇控制命令行工具。程序通过 IOKit 连接 AppleSMC，无需第三方 Rust 依赖。

## 构建和运行

在 macOS 上使用 Rust 1.85 或更新版本及 Xcode Command Line Tools。

```sh
cargo build --release --locked
./target/release/fans status
sudo ./target/release/fans set 0 3500 --seconds 15
sudo ./target/release/fans auto
```

- `status` 显示每个风扇的实际转速、目标转速、最小和最大转速，以及控制模式。无参数时运行同一命令。编号从 0 开始，`system` 表示 macOS 正在管理风扇，当前转速可以为 0。
- `set <编号|all> <RPM> [--seconds <秒数>]` 临时设定一个或全部风扇的转速。示例中的 3500 要处于所选风扇各自的 `MIN` 和 `MAX` 之间。默认持续 60 秒。计时从 SMC 回读确认设定后开始。计时结束、按 Ctrl-C、收到 SIGTERM 或 SIGHUP 时，程序尝试恢复自动控制并回读确认。
- `auto [编号|all]` 将风扇交还给 macOS。默认恢复全部并清除可能遗留的 `Ftst` 标志。如果设速进程仍在运行，在它的终端按 Ctrl-C 可提前恢复。设速进程被 SIGKILL 终止后，可用 `auto` 恢复。
- 查询不需要 `sudo`。设速和恢复需要管理员权限。手动设速会覆盖 macOS 的自动调速，固件提供的转速范围只用于校验可设定值。

## 兼容性与验证

程序按 SMC 键探测新旧接口，包括 Apple Silicon 的 `F<n>md`／`F<n>Md` 与旧款机型的 `FS! ` 位掩码。部分机型在系统模式下拒绝直接切换，程序会在 `Ftst` 存在时请求短暂接管。若固件拒绝或收回控制，程序会报告错误并尝试恢复。无风扇机型会显示相应信息。接口资料见 [Apple Silicon SMC 研究](https://github.com/agoodkind/macos-smc-fan/blob/main/docs/research.md) 和 [旧款 Mac 的 SMC 键实现](https://github.com/hholtmann/smcFanControl/blob/master/smc-command/smc.c)。

已在 MacBook Pro（M4 Max，Mac16,5，macOS 27.2.1）实测查询、单风扇和双风扇设速以及恢复自动控制。0 号风扇从 0 RPM 升至约 3500 RPM，12 秒到期后回到 `auto`。两只风扇设为 3200 RPM 后，收到 SIGTERM 时均提前回到 `auto`。旧款 Intel 接口目前经过模拟测试。

`cargo test --locked` 使用模拟 SMC 检查转速编码、限速校验、取消和部分写入失败后的恢复。在真机上，可在 `set` 运行期间从另一终端执行 `status`，查看 `TARGET`、`MODE` 和实际转速。退出后再次查询，确认风扇回到 `auto` 或 `system`。
