// 打印指定 PID 的顶层窗口 number 与 bounds（UI 审计脚本用）。
// 用法: xcrun swift scripts/ui_window_id.swift <pid> [main|float]
//   main（默认）= 面积最大的窗口（主窗）；float = 宽度 ≤ 420 的小窗（悬浮窗）。
import CoreGraphics
import Foundation

let pid = Int32(CommandLine.arguments.dropFirst().first ?? "0") ?? 0
let mode = CommandLine.arguments.count > 2 ? CommandLine.arguments[2] : "main"
let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
var best: (Int, [String: Any])?
var bestScore = -Double.infinity
for window in list {
    let ownerPid = window[kCGWindowOwnerPID as String] as? Int32 ?? -1
    guard ownerPid == pid else { continue }
    let number = window[kCGWindowNumber as String] as? Int ?? -1
    let bounds = window[kCGWindowBounds as String] as? [String: Any] ?? [:]
    let width = bounds["Width"] as? Double ?? 0
    let height = bounds["Height"] as? Double ?? 0
    guard width > 100, height > 20 else { continue }
    let score = mode == "float" ? (width <= 420 ? -width : -1_000_000 - width) : width * height
    if score > bestScore {
        bestScore = score
        best = (number, bounds)
    }
}
if let (number, bounds) = best {
    let width = bounds["Width"] as? Double ?? 0
    let height = bounds["Height"] as? Double ?? 0
    print("\(number) \(Int(width)) \(Int(height))")
} else {
    exit(2)
}
