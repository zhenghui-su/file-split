# 表格分割助手

## 应用图标

| 用途 | 素材文件 | 尺寸 |
| --- | --- | --- |
| 图标源文件 | `src-tauri/icons/panda.png` | 512 × 512 px，透明 PNG |
| macOS 菜单栏和 Windows 托盘 | `src-tauri/icons/tray-icon.png` | 32 × 32 px，透明 PNG |
| macOS Dock 和 Finder | `src-tauri/icons/icon.icns` | 多尺寸图标 |
| Windows 应用和任务栏 | `src-tauri/icons/icon.ico` | 多尺寸图标 |

更换源文件后，运行以下命令更新应用图标与托盘图标，再重新构建。

```sh
pnpm tauri icon src-tauri/icons/panda.png
cp src-tauri/icons/32x32.png src-tauri/icons/tray-icon.png
pnpm tauri build
```

开发时，Dock 和托盘图标由 Rust 可执行文件加载。更换图标后，先在终端按 `Ctrl+C` 结束当前开发进程，再运行 `pnpm tauri dev`。
