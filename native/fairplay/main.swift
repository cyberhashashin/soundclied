// scl-fairplay — macOS FairPlay playback helper for scl.
//
// Reads JSON commands from stdin, writes JSON events to stdout. Uses
// AVContentKeySession(.fairPlayStreaming) + AVPlayer on SoundCloud's
// cbc-encrypted HLS playlist. No WebView, no Widevine, no key extraction.
//
// Commands:
//   {"cmd":"load","playlist":"https://…/playlist.m3u8","asset_id":"…","autoplay":true}
//   {"cmd":"play"} / {"cmd":"pause"} / {"cmd":"stop"} / {"cmd":"quit"}
//   {"cmd":"seek","ms":1234}
//   {"cmd":"volume","value":0…100}
//
// Events: ready, loaded, state{paused}, position{ms,duration_ms,paused}, key,
// ended, error{message}.

import AVFoundation
import Foundation

let certificateURL = URL(string: "https://license.media-streaming.soundcloud.cloud/playback/fairplay")!
let licenseURL = certificateURL
let userAgent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) "
    + "AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"

func emit(_ event: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: event),
          let line = String(data: data, encoding: .utf8) else { return }
    print(line)
    fflush(stdout)
}

func emitError(_ message: String) {
    emit(["ev": "error", "message": message])
}

final class KeyDelegate: NSObject, AVContentKeySessionDelegate {
    let assetId: String
    let urlSession: URLSession

    init(assetId: String) {
        self.assetId = assetId
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 30
        self.urlSession = URLSession(configuration: config)
        super.init()
    }

    func contentKeySession(_ session: AVContentKeySession, didProvide keyRequest: AVContentKeyRequest) {
        handle(keyRequest)
    }

    func contentKeySession(
        _ session: AVContentKeySession,
        didProvideRenewingContentKeyRequest keyRequest: AVContentKeyRequest
    ) {
        handle(keyRequest)
    }

    private func handle(_ keyRequest: AVContentKeyRequest) {
        var certificateRequest = URLRequest(url: certificateURL)
        certificateRequest.setValue(userAgent, forHTTPHeaderField: "User-Agent")
        urlSession.dataTask(with: certificateRequest) { data, _, error in
            guard let certificate = data, !certificate.isEmpty else {
                let message = "certificate failed: \(error?.localizedDescription ?? "empty response")"
                emitError(message)
                keyRequest.processContentKeyResponseError(
                    error ?? NSError(domain: "scl-fairplay", code: 1,
                                     userInfo: [NSLocalizedDescriptionKey: message])
                )
                return
            }

            keyRequest.makeStreamingContentKeyRequestData(
                forApp: certificate,
                contentIdentifier: Data(self.assetId.utf8),
                options: nil
            ) { spc, spcError in
                guard let spc, !spc.isEmpty else {
                    let message = "SPC failed: \(spcError?.localizedDescription ?? "empty request")"
                    emitError(message)
                    keyRequest.processContentKeyResponseError(
                        spcError ?? NSError(domain: "scl-fairplay", code: 2,
                                            userInfo: [NSLocalizedDescriptionKey: message])
                    )
                    return
                }

                var licenseRequest = URLRequest(url: licenseURL)
                licenseRequest.httpMethod = "POST"
                licenseRequest.setValue(
                    "application/x-www-form-urlencoded",
                    forHTTPHeaderField: "Content-Type"
                )
                licenseRequest.setValue(userAgent, forHTTPHeaderField: "User-Agent")
                let body = "spc=\(spc.base64EncodedString())&assetId=\(self.assetId)"
                licenseRequest.httpBody = Data(body.utf8)

                self.urlSession.dataTask(with: licenseRequest) { ckc, response, licenseError in
                    let status = (response as? HTTPURLResponse)?.statusCode ?? -1
                    guard let ckc, !ckc.isEmpty, status == 200 else {
                        let message = "license failed: HTTP \(status) "
                            + "\(licenseError?.localizedDescription ?? "")"
                        emitError(message)
                        keyRequest.processContentKeyResponseError(
                            licenseError ?? NSError(domain: "scl-fairplay", code: status,
                                                    userInfo: [NSLocalizedDescriptionKey: message])
                        )
                        return
                    }

                    // SoundCloud returns the CKC as base64 text.
                    let keyBytes: Data
                    if let text = String(data: ckc, encoding: .utf8)?
                        .trimmingCharacters(in: .whitespacesAndNewlines),
                       let decoded = Data(base64Encoded: text), !decoded.isEmpty {
                        keyBytes = decoded
                    } else {
                        keyBytes = ckc
                    }
                    DispatchQueue.main.async {
                        keyRequest.processContentKeyResponse(
                            AVContentKeyResponse(fairPlayStreamingKeyResponseData: keyBytes)
                        )
                        emit(["ev": "key", "bytes": keyBytes.count])
                    }
                }.resume()
            }
        }.resume()
    }
}

final class FairplayPlayer {
    private var player: AVPlayer?
    private var item: AVPlayerItem?
    private var keySession: AVContentKeySession?
    private var keyDelegate: KeyDelegate?
    private var timer: Timer?
    private var endObserver: NSObjectProtocol?

    func handle(_ command: [String: Any]) {
        switch command["cmd"] as? String ?? "" {
        case "load":
            guard let playlist = command["playlist"] as? String,
                  let assetId = command["asset_id"] as? String else {
                emitError("load needs playlist and asset_id")
                return
            }
            let autoplay = command["autoplay"] as? Bool ?? true
            load(playlist: playlist, assetId: assetId, autoplay: autoplay)
        case "play":
            player?.play()
            emit(["ev": "state", "paused": false])
        case "pause":
            player?.pause()
            emit(["ev": "state", "paused": true])
        case "seek":
            if let ms = command["ms"] as? Double {
                player?.seek(
                    to: CMTime(value: Int64(ms), timescale: 1000),
                    toleranceBefore: .zero,
                    toleranceAfter: .zero
                )
            }
        case "volume":
            if let value = command["value"] as? Double {
                player?.volume = Float(max(0.0, min(100.0, value)) / 100.0)
            }
        case "stop":
            stop()
        case "quit":
            stop()
            exit(0)
        default:
            emitError("unknown command")
        }
    }

    private func load(playlist: String, assetId: String, autoplay: Bool) {
        stop()
        guard let url = URL(string: playlist) else {
            emitError("invalid playlist URL")
            return
        }

        let session = AVContentKeySession(keySystem: .fairPlayStreaming)
        let delegate = KeyDelegate(assetId: assetId)
        session.setDelegate(delegate, queue: .main)
        let asset = AVURLAsset(url: url)
        session.addContentKeyRecipient(asset)
        let item = AVPlayerItem(asset: asset)
        let player = AVPlayer(playerItem: item)

        self.keySession = session
        self.keyDelegate = delegate
        self.item = item
        self.player = player

        let timer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
            self?.tick()
        }
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer

        self.endObserver = NotificationCenter.default.addObserver(
            forName: .AVPlayerItemDidPlayToEndTime,
            object: item,
            queue: .main
        ) { [weak self] _ in
            emit(["ev": "ended"])
            self?.emitState(paused: true)
        }

        emit(["ev": "loaded"])
        if autoplay {
            player.play()
        }
        emitState(paused: !autoplay)
    }

    private func tick() {
        guard let player, let item else { return }
        let position = CMTimeGetSeconds(player.currentTime())
        var event: [String: Any] = [
            "ev": "position",
            "ms": Int(max(0, position.isFinite ? position : 0) * 1000),
            "paused": player.timeControlStatus != .playing,
        ]
        let duration = CMTimeGetSeconds(item.duration)
        if duration.isFinite, duration > 0 {
            event["duration_ms"] = Int(duration * 1000)
        }
        emit(event)
        if item.status == .failed {
            emitError(item.error?.localizedDescription ?? "playback item failed")
        }
    }

    private func emitState(paused: Bool) {
        emit(["ev": "state", "paused": paused])
    }

    private func stop() {
        timer?.invalidate()
        timer = nil
        if let observer = endObserver {
            NotificationCenter.default.removeObserver(observer)
            endObserver = nil
        }
        player?.pause()
        player?.replaceCurrentItem(with: nil)
        keySession?.expire()
        player = nil
        item = nil
        keySession = nil
        keyDelegate = nil
    }
}

let fairplay = FairplayPlayer()
emit(["ev": "ready"])

DispatchQueue.global().async {
    while let line = readLine(strippingNewline: true) {
        if line.isEmpty { continue }
        guard let data = line.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { continue }
        DispatchQueue.main.async { fairplay.handle(object) }
    }
    DispatchQueue.main.async { exit(0) }
}

RunLoop.main.run()
