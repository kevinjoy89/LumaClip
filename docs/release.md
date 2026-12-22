# 发布与恢复说明

## 构建质量门槛

每次发布前在三种 CI 操作系统上执行以下检查。

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo build --workspace --all-features
```

## 性能检查

质量检查应使用 `clipboard_domain::fixtures::generate_records(10_000)` 生成确定性数据，记录以下指标并附在发布说明中。

- 冷启动到服务可用
- 全局快捷键事件到 Quick Picker 首帧状态
- 10,000 条记录的搜索耗时和分页耗时
- 10,000 条记录的列表滚动状态更新耗时
- 后台空闲时的进程和线程占用

测试以应用服务端口为边界，不连接真实数据库、剪切板或网络。平台构建负责验证条件编译和适配器边界，平台集成测试负责验证真实权限和窗口行为。

## 历史恢复

正常退出或进程被终止后，下一次启动会重新打开本地历史文件及表示伴随文件。文件无法读取或编码损坏时，服务返回稳定的 `history_read_failed` 或 `history_decode_failed` 错误代码，界面应提示用户备份并删除损坏数据后重启。损坏历史不能阻止 Quick Picker 显示能力状态。

## 隐私回归

发布前应确认敏感内容不会出现在历史文件、`.representations` 文件、缩略图缓存、通知正文或诊断日志中。暂停采集期间的内容不得在恢复后补录，来源应用忽略规则应在重启后继续生效。

## Wayland 发布说明

发布说明必须列出测试过的 compositor、data-control、GlobalShortcuts portal 和自动粘贴权限。未探测到能力时使用“能力不可用”或“手动复制降级”描述，避免把单一 compositor 的结果描述成通用支持。
