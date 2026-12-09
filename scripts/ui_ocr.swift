// 对截图做文字识别（UI 审计用）：xcrun swift scripts/ui_ocr.swift <png>
// 输出每行识别到的文字（zh-Hans + en-US）。
import AppKit
import Vision

let path = CommandLine.arguments.dropFirst().first ?? ""
guard let image = NSImage(contentsOfFile: path),
      let tiff = image.tiffRepresentation,
      let bitmap = NSBitmapImageRep(data: tiff),
      let cgImage = bitmap.cgImage
else {
    FileHandle.standardError.write("ui_ocr: cannot load \(path)\n".data(using: .utf8)!)
    exit(2)
}
let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.recognitionLanguages = ["zh-Hans", "en-US"]
request.usesLanguageCorrection = false
do {
    try VNImageRequestHandler(cgImage: cgImage, options: [:]).perform([request])
} catch {
    FileHandle.standardError.write("ui_ocr: \(error)\n".data(using: .utf8)!)
    exit(2)
}
for result in request.results ?? [] {
    if let text = result.topCandidates(1).first?.string {
        print(text)
    }
}
