# fans

用 Rust 实现的 macOS 风扇控制命令行工具。程序通过 IOKit 连接 AppleSMC，无需第三方 Rust 依赖。

## 构建和运行

在 macOS 上使用 Rust 1.85 或更新版本及 Xcode Command Line Tools。

```sh
cargo build --release --locked
./target/release/fans status
sudo ./target/release/fans set 0 3500 -t 15
```

可以随时用新的设速命令覆盖正在运行的设定。下例以各自最高转速的 60% 不限时运行。

```sh
sudo ./target/release/fans set all 60%
```

要恢复自动调速，执行以下命令。

```sh
sudo ./target/release/fans auto
```

- `status` 显示每个风扇的实际转速、目标转速、最小和最大转速，以及控制模式。无参数时运行同一命令。编号从 0 开始，`system` 表示 macOS 正在管理风扇，当前转速可以为 0。
- `set <编号|all> <转速> [-t <秒数>]` 在后台控制转速。转速可写为正整数 RPM、`min`、`max` 或百分比。每只风扇单独使用自己的 `MIN` 和 `MAX`，所以 `set all 60%` 将每只风扇设为各自最大转速的 60%。百分比须大于 0 且不超过 100。目标超出任一所选风扇的转速范围时整条命令会报错。
- 新的 `set` 会替换原设定，并从新目标回读确认后重新计时。新命令未选中的旧风扇恢复自动调速。目标校验失败时，原设定继续运行。
- 命令完成校验后即返回。省略 `-t` 或使用 `-t 0` 时不限时，关闭终端后仍可运行，重启后需要重新设定。
- `auto [编号|all]` 将风扇交还给 macOS。定时与不限时的后台控制均可用此命令停止。指定编号时仅恢复该风扇，默认恢复全部并清除可能遗留的 `Ftst` 标志。
- 查询不需要 `sudo`。设速和恢复需要管理员权限。手动设速会覆盖 macOS 的自动调速，固件提供的转速范围只用于校验可设定值。

## 兼容性与验证

程序按 SMC 键探测新旧接口，包括 Apple Silicon 的 `F<n>md`／`F<n>Md` 与旧款机型的 `FS! ` 位掩码。部分机型在系统模式下拒绝直接切换，程序会在 `Ftst` 存在时请求接管，通常需要数秒。可通过 `fans status` 确认目标和模式。不设时限时，后台进程会尝试重新应用被短暂收回的设定。若固件拒绝设定或连续收回控制，进程会尝试恢复自动控制，并在系统日志中记录错误。无风扇机型会显示相应信息。接口资料见 [Apple Silicon SMC 研究](https://github.com/agoodkind/macos-smc-fan/blob/main/docs/research.md) 和 [旧款 Mac 的 SMC 键实现](https://github.com/hholtmann/smcFanControl/blob/master/smc-command/smc.c)。

已在 MacBook Pro（M4 Max，Mac16,5，macOS 27.2.1）实测定时和不限时后台设速。单风扇设为 3500 RPM 后在计时结束时恢复自动调速。双风扇以 3300 RPM 为目标运行时，`auto 0` 只释放 0 号风扇，`auto` 随后释放另一只风扇。旧款 Intel 接口目前经过模拟测试。

`cargo test --locked` 使用模拟 SMC 检查转速编码、限速校验、定时结束、单独释放风扇和部分写入失败后的恢复。在真机上，执行 `set` 后可用 `status` 查看 `TARGET`、`MODE` 和实际转速。计时结束或执行 `auto` 后再次查询，确认风扇回到 `auto` 或 `system`。
