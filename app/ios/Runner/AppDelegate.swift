import AVFoundation
import Flutter
import UIKit
import UserNotifications
import WebKit

@main
@objc class AppDelegate: FlutterAppDelegate, FlutterImplicitEngineDelegate {
  override func application(
    _ application: UIApplication,
    didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
  ) -> Bool {
    return super.application(application, didFinishLaunchingWithOptions: launchOptions)
  }

  func didInitializeImplicitFlutterEngine(_ engineBridge: FlutterImplicitEngineBridge) {
    GeneratedPluginRegistrant.register(with: engineBridge.pluginRegistry)
    if let registrar = engineBridge.pluginRegistry.registrar(forPlugin: "VolnaVkAuth") {
      VolnaVkAuth.register(with: registrar)
    }
    if let registrar = engineBridge.pluginRegistry.registrar(forPlugin: "VolnaBackground") {
      VolnaBackground.register(with: registrar)
    }
    if let registrar = engineBridge.pluginRegistry.registrar(forPlugin: "VolnaMedia") {
      VolnaMedia.register(with: registrar)
    }
  }
}

/// Сжатие видео перед отправкой на iOS (AVAssetExportSession, 720p).
final class VolnaMedia: NSObject, FlutterPlugin {
  static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(
      name: "ru.volna/media",
      binaryMessenger: registrar.messenger()
    )
    registrar.addMethodCallDelegate(VolnaMedia(), channel: channel)
  }

  func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    switch call.method {
    case "compressVideo":
      guard
        let args = call.arguments as? [String: Any],
        let path = args["path"] as? String,
        !path.isEmpty
      else {
        result(
          FlutterError(
            code: "bad_args",
            message: "Не передан путь к видео.",
            details: nil
          )
        )
        return
      }
      compressVideo(path: path, result: result)
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  private func compressVideo(path: String, result: @escaping FlutterResult) {
    guard FileManager.default.fileExists(atPath: path) else {
      result(
        FlutterError(
          code: "not_found",
          message: "Видеофайл не найден.",
          details: nil
        )
      )
      return
    }
    let inputUrl = URL(fileURLWithPath: path)
    let outputUrl = FileManager.default.temporaryDirectory
      .appendingPathComponent("volna_video_\(UUID().uuidString).mp4")
    try? FileManager.default.removeItem(at: outputUrl)
    let asset = AVURLAsset(url: inputUrl)
    guard let export = AVAssetExportSession(
      asset: asset,
      presetName: AVAssetExportPreset1280x720
    ) else {
      result(
        FlutterError(
          code: "compress_failed",
          message: "Не удалось подготовить сжатие видео.",
          details: nil
        )
      )
      return
    }
    export.outputURL = outputUrl
    export.outputFileType = .mp4
    export.shouldOptimizeForNetworkUse = true
    export.exportAsynchronously {
      DispatchQueue.main.async {
        if export.status == .completed,
          FileManager.default.fileExists(atPath: outputUrl.path)
        {
          result(outputUrl.path)
        } else {
          try? FileManager.default.removeItem(at: outputUrl)
          result(
            FlutterError(
              code: "compress_failed",
              message: export.error?.localizedDescription ?? "Не удалось сжать видео.",
              details: nil
            )
          )
        }
      }
    }
  }
}

/// Фоновая работа и локальные уведомления на iOS.
/// iOS не разрешает держать сетевой сокет в фоне бесконечно без push-сервера,
/// поэтому запрашиваем разрешение на уведомления, даём приложению короткое
/// окно дожития после сворачивания и показываем локальные уведомления.
final class VolnaBackground: NSObject, FlutterPlugin, UNUserNotificationCenterDelegate {
  private static var shared: VolnaBackground?
  private var backgroundTask: UIBackgroundTaskIdentifier = .invalid

  static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(
      name: "ru.volna/background",
      binaryMessenger: registrar.messenger()
    )
    let instance = VolnaBackground()
    Self.shared = instance
    UNUserNotificationCenter.current().delegate = instance
    registrar.addMethodCallDelegate(instance, channel: channel)
  }

  /// Показывать баннеры и звук, даже когда приложение открыто (например,
  /// пользователь на вкладке профиля или чат свёрнут).
  func userNotificationCenter(
    _ center: UNUserNotificationCenter,
    willPresent notification: UNNotification,
    withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
  ) {
    completionHandler([.banner, .sound, .badge])
  }

  func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    switch call.method {
    case "liquidGlassEnabled":
      // Как в системных приложениях: «жидкое стекло» доступно на iOS 26+,
      // если пользователь не включил «Уменьшение прозрачности».
      let major = ProcessInfo.processInfo.operatingSystemVersion.majorVersion
      let enabled = major >= 26 && !UIAccessibility.isReduceTransparencyEnabled
      result(enabled)
    case "requestNotificationPermission":
      UNUserNotificationCenter.current().requestAuthorization(
        options: [.alert, .badge, .sound]
      ) { granted, _ in
        DispatchQueue.main.async { result(granted) }
      }
    case "isNotificationPermissionGranted":
      UNUserNotificationCenter.current().getNotificationSettings { settings in
        let granted = settings.authorizationStatus == .authorized ||
          settings.authorizationStatus == .provisional
        DispatchQueue.main.async { result(granted) }
      }
    case "startBackground":
      DispatchQueue.main.async {
        if self.backgroundTask == .invalid {
          self.backgroundTask = UIApplication.shared.beginBackgroundTask(
            withName: "VolnaChat"
          ) { [weak self] in
            self?.endBackgroundTask()
          }
        }
        // Постоянная фоновая работа на iOS без push-сервера невозможна.
        result(false)
      }
    case "stopBackground":
      DispatchQueue.main.async {
        self.endBackgroundTask()
        result(nil)
      }
    case "showNotification":
      guard let args = call.arguments as? [String: Any] else {
        result(false)
        return
      }
      let title = args["title"] as? String ?? "Волна"
      let body = args["body"] as? String ?? ""
      let content = UNMutableNotificationContent()
      content.title = title
      content.body = body
      content.sound = .default
      let request = UNNotificationRequest(
        identifier: "volna-\(UUID().uuidString)",
        content: content,
        trigger: UNTimeIntervalNotificationTrigger(timeInterval: 0.1, repeats: false)
      )
      UNUserNotificationCenter.current().getNotificationSettings { settings in
        let allowed = settings.authorizationStatus == .authorized ||
          settings.authorizationStatus == .provisional
        guard allowed else {
          DispatchQueue.main.async { result(false) }
          return
        }
        UNUserNotificationCenter.current().add(request) { error in
          DispatchQueue.main.async { result(error == nil) }
        }
      }
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  private func endBackgroundTask() {
    if backgroundTask != .invalid {
      UIApplication.shared.endBackgroundTask(backgroundTask)
      backgroundTask = .invalid
    }
  }
}

/// Вход в VK на iOS: нативный WKWebView поверх интерфейса Flutter.
///
/// Повторяет сценарий десктопного окна входа: ждёт колбэк VK
/// (`blank.html#access_token=…` / `#error=…`), при `silent_token` один раз
/// прогревает vk.com и повторяет вход. Разбор URL и сохранение токена
/// остаются в Dart (`lib/services/vk_auth.dart`).
final class VolnaVkAuth: NSObject, FlutterPlugin {
  private static let channelName = "ru.volna/vk_auth"

  private var session: VkAuthSession?

  static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(
      name: channelName,
      binaryMessenger: registrar.messenger()
    )
    let instance = VolnaVkAuth()
    registrar.addMethodCallDelegate(instance, channel: channel)
  }

  func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    switch call.method {
    case "login":
      guard
        let args = call.arguments as? [String: Any],
        let raw = args["url"] as? String,
        let url = URL(string: raw)
      else {
        result(
          FlutterError(
            code: "bad_args",
            message: "Не передан адрес входа VK.",
            details: nil
          )
        )
        return
      }
      if session != nil {
        result(
          FlutterError(
            code: "busy",
            message: "Окно входа VK уже открыто.",
            details: nil
          )
        )
        return
      }
      guard let presenter = VolnaVkAuth.topViewController() else {
        result(
          FlutterError(
            code: "no_presenter",
            message: "Не удалось открыть окно входа VK.",
            details: nil
          )
        )
        return
      }
      let created = VkAuthSession(
        authUrl: url,
        presenter: presenter
      ) { [weak self] callbackUrl in
        self?.session = nil
        result(callbackUrl)
      }
      session = created
      created.start()
    case "cancel":
      session?.cancel()
      result(nil)
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  private static func topViewController() -> UIViewController? {
    let windows = UIApplication.shared.connectedScenes
      .compactMap { $0 as? UIWindowScene }
      .flatMap { $0.windows }
    guard let window = windows.first(where: { $0.isKeyWindow }) ?? windows.first else {
      return nil
    }
    var top = window.rootViewController
    while let presented = top?.presentedViewController, !presented.isBeingDismissed {
      top = presented
    }
    return top
  }

  // MARK: - Разбор URL колбэка VK (зеркало lib/services/vk_oauth.dart)

  enum CallbackKind {
    case token
    case error
    case code
    case silent
  }

  static func unwrapEvaluatedUrl(_ raw: String) -> String {
    var value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    if value.count >= 2 {
      let first = value.first!
      let last = value.last!
      if (first == "\"" && last == "\"") || (first == "'" && last == "'") {
        value = String(value.dropFirst().dropLast())
      }
    }
    return value
      .replacingOccurrences(of: "\\\"", with: "\"")
      .replacingOccurrences(of: "\\/", with: "/")
  }

  static func isVkHost(_ host: String) -> Bool {
    let value = host.lowercased()
    return value == "vk.com" || value.hasSuffix(".vk.com") ||
      value == "vk.ru" || value.hasSuffix(".vk.ru")
  }

  private static func hostOf(_ value: String) -> String? {
    guard let scheme = value.range(of: "://") else { return nil }
    let rest = value[scheme.upperBound...]
    let end = rest.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? rest.endIndex
    var host = String(rest[..<end])
    if let at = host.lastIndex(of: "@") {
      host = String(host[host.index(after: at)...])
    }
    if let colon = host.firstIndex(of: ":") {
      host = String(host[..<colon])
    }
    return host.isEmpty ? nil : host
  }

  private static func decodeComponent(_ raw: String) -> String {
    return raw.removingPercentEncoding ?? raw
  }

  private static func readPairs(_ raw: String, into out: inout [String: String]) {
    if raw.isEmpty { return }
    for part in raw.split(separator: "&", omittingEmptySubsequences: true) {
      let piece = String(part)
      let eq = piece.firstIndex(of: "=")
      let rawKey = eq.map { String(piece[..<$0]) } ?? piece
      let rawValue = eq.map { String(piece[piece.index(after: $0)...]) } ?? ""
      let key = decodeComponent(rawKey)
      if key.isEmpty { continue }
      out[key] = decodeComponent(rawValue)
    }
  }

  private static func nonEmpty(_ value: String?) -> String? {
    guard
      let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines),
      !trimmed.isEmpty
    else {
      return nil
    }
    return trimmed
  }

  private static let silentRegex = try! NSRegularExpression(
    pattern: "type\\s*[:=]\\s*[\"']?silent_token",
    options: [.caseInsensitive]
  )

  private static func looksSilent(_ value: String?) -> Bool {
    guard let value = value else { return false }
    let cleaned = value.replacingOccurrences(of: "\\", with: "")
    let range = NSRange(cleaned.startIndex..<cleaned.endIndex, in: cleaned)
    return silentRegex.firstMatch(in: cleaned, options: [], range: range) != nil
  }

  static func classify(_ raw: String) -> CallbackKind? {
    let value = unwrapEvaluatedUrl(raw)
    guard let host = hostOf(value), isVkHost(host) else { return nil }

    let hashAt = value.firstIndex(of: "#")
    let beforeFragment = hashAt.map { String(value[..<$0]) } ?? value
    let fragment = hashAt.map { String(value[value.index(after: $0)...]) } ?? ""

    var params: [String: String] = [:]
    if let queryAt = beforeFragment.firstIndex(of: "?") {
      readPairs(String(beforeFragment[beforeFragment.index(after: queryAt)...]), into: &params)
    }
    readPairs(fragment, into: &params)
    if params.isEmpty { return nil }

    if nonEmpty(params["access_token"]) != nil { return .token }
    if nonEmpty(params["error"]) != nil || nonEmpty(params["error_code"]) != nil {
      return .error
    }
    if nonEmpty(params["code"]) != nil { return .code }

    let payload = params["payload"]
    let type = params["type"]
    if params["silent_token"] != nil ||
      looksSilent(payload) ||
      looksSilent(type) ||
      looksSilent(fragment) ||
      nonEmpty(type) == "silent_token"
    {
      return .silent
    }
    return nil
  }
}

/// Одна сессия входа: модальный экран с WKWebView, опрос `window.location.href`
/// и навигационный делегат, который перехватывает колбэк VK.
private final class VkAuthSession: NSObject, WKNavigationDelegate, WKUIDelegate {
  private let authUrl: URL
  private weak var presenter: UIViewController?
  private let completion: (String?) -> Void

  private var webView: WKWebView?
  private var container: UIViewController?
  private var pollTimer: Timer?
  private var finished = false
  private var silentRestarts = 0
  private var lastHandledCallback: String?

  private let maxSilentRestarts = 1
  private let warmupDelay: TimeInterval = 2.0
  private let warmupUrl = URL(string: "https://vk.com/")!
  private let pollInterval: TimeInterval = 0.5

  init(
    authUrl: URL,
    presenter: UIViewController,
    completion: @escaping (String?) -> Void
  ) {
    self.authUrl = authUrl
    self.presenter = presenter
    self.completion = completion
    super.init()
  }

  func start() {
    guard let presenter = presenter else {
      finish(nil)
      return
    }

    let surface = UIColor(red: 0.067, green: 0.102, blue: 0.188, alpha: 1.0)
    let background = UIColor(red: 0.043, green: 0.078, blue: 0.157, alpha: 1.0)
    let aqua = UIColor(red: 0.231, green: 0.851, blue: 0.784, alpha: 1.0)
    let textColor = UIColor(red: 0.945, green: 0.961, blue: 0.992, alpha: 1.0)

    let config = WKWebViewConfiguration()
    config.websiteDataStore = .default()
    config.defaultWebpagePreferences.allowsContentJavaScript = true
    config.preferences.javaScriptCanOpenWindowsAutomatically = true

    let web = WKWebView(frame: .zero, configuration: config)
    web.navigationDelegate = self
    web.uiDelegate = self
    web.allowsBackForwardNavigationGestures = true
    web.isOpaque = false
    web.backgroundColor = background
    web.scrollView.backgroundColor = background
    web.translatesAutoresizingMaskIntoConstraints = false
    webView = web

    let controller = VkAuthContainerController()
    controller.view.backgroundColor = surface

    let topBar = UIView()
    topBar.translatesAutoresizingMaskIntoConstraints = false
    topBar.backgroundColor = surface

    let titleLabel = UILabel()
    titleLabel.translatesAutoresizingMaskIntoConstraints = false
    titleLabel.text = "Вход в VK"
    titleLabel.font = UIFont.systemFont(ofSize: 17, weight: .bold)
    titleLabel.textColor = textColor

    let cancelButton = UIButton(type: .system)
    cancelButton.translatesAutoresizingMaskIntoConstraints = false
    cancelButton.setTitle("Отмена", for: .normal)
    cancelButton.setTitleColor(aqua, for: .normal)
    cancelButton.titleLabel?.font = UIFont.systemFont(ofSize: 16, weight: .semibold)
    cancelButton.addTarget(self, action: #selector(cancelTapped), for: .touchUpInside)

    let separator = UIView()
    separator.translatesAutoresizingMaskIntoConstraints = false
    separator.backgroundColor = UIColor(red: 0.157, green: 0.227, blue: 0.376, alpha: 1.0)

    topBar.addSubview(titleLabel)
    topBar.addSubview(cancelButton)
    topBar.addSubview(separator)
    controller.view.addSubview(topBar)
    controller.view.addSubview(web)

    let guide = controller.view.safeAreaLayoutGuide
    NSLayoutConstraint.activate([
      topBar.topAnchor.constraint(equalTo: guide.topAnchor),
      topBar.leadingAnchor.constraint(equalTo: controller.view.leadingAnchor),
      topBar.trailingAnchor.constraint(equalTo: controller.view.trailingAnchor),
      topBar.heightAnchor.constraint(equalToConstant: 50),

      titleLabel.centerXAnchor.constraint(equalTo: topBar.centerXAnchor),
      titleLabel.centerYAnchor.constraint(equalTo: topBar.centerYAnchor),

      cancelButton.leadingAnchor.constraint(equalTo: topBar.leadingAnchor, constant: 12),
      cancelButton.centerYAnchor.constraint(equalTo: topBar.centerYAnchor),
      cancelButton.heightAnchor.constraint(equalToConstant: 44),

      separator.leadingAnchor.constraint(equalTo: topBar.leadingAnchor),
      separator.trailingAnchor.constraint(equalTo: topBar.trailingAnchor),
      separator.bottomAnchor.constraint(equalTo: topBar.bottomAnchor),
      separator.heightAnchor.constraint(equalToConstant: 1),

      web.topAnchor.constraint(equalTo: topBar.bottomAnchor),
      web.leadingAnchor.constraint(equalTo: controller.view.leadingAnchor),
      web.trailingAnchor.constraint(equalTo: controller.view.trailingAnchor),
      web.bottomAnchor.constraint(equalTo: controller.view.bottomAnchor),
    ])

    controller.modalPresentationStyle = .fullScreen
    container = controller

    presenter.present(controller, animated: true) { [weak self] in
      guard let self = self, !self.finished else { return }
      self.webView?.load(URLRequest(url: self.authUrl))
    }
    startPolling()
  }

  @objc private func cancelTapped() {
    finish(nil)
  }

  /// Вызывается из Dart по таймауту ожидания входа.
  func cancel() {
    finish(nil)
  }

  private func startPolling() {
    let timer = Timer(timeInterval: pollInterval, repeats: true) { [weak self] _ in
      self?.poll()
    }
    RunLoop.main.add(timer, forMode: .common)
    pollTimer = timer
  }

  private func poll() {
    if finished { return }
    webView?.evaluateJavaScript("window.location.href") { [weak self] value, _ in
      guard
        let self = self,
        !self.finished,
        let raw = value as? String,
        !raw.isEmpty
      else {
        return
      }
      let url = VolnaVkAuth.unwrapEvaluatedUrl(raw)
      guard let kind = VolnaVkAuth.classify(url) else { return }
      if url == self.lastHandledCallback { return }
      self.handleCallback(url, kind: kind)
    }
  }

  private func handleCallback(_ raw: String, kind: VolnaVkAuth.CallbackKind) {
    if finished { return }
    switch kind {
    case .token, .error, .code:
      finish(raw)
    case .silent:
      if silentRestarts < maxSilentRestarts {
        silentRestarts += 1
        lastHandledCallback = raw
        // Прогреваем vk.com, чтобы VK показал «Продолжить как …»
        // и на втором проходе вернул access_token.
        webView?.load(URLRequest(url: warmupUrl))
        DispatchQueue.main.asyncAfter(deadline: .now() + warmupDelay) { [weak self] in
          guard let self = self, !self.finished else { return }
          self.lastHandledCallback = nil
          self.webView?.load(URLRequest(url: self.authUrl))
        }
      } else {
        // Второй silent_token подряд: отдаём URL в Dart, он покажет ошибку.
        finish(raw)
      }
    }
  }

  private func finish(_ callbackUrl: String?) {
    if finished { return }
    finished = true
    pollTimer?.invalidate()
    pollTimer = nil
    webView?.stopLoading()
    webView?.navigationDelegate = nil
    webView?.uiDelegate = nil

    let done = completion
    let controller = container
    container = nil
    if let controller = controller, controller.presentingViewController != nil {
      controller.dismiss(animated: true) {
        done(callbackUrl)
      }
    } else {
      done(callbackUrl)
    }
  }

  // MARK: - WKNavigationDelegate

  func webView(
    _ webView: WKWebView,
    decidePolicyFor navigationAction: WKNavigationAction,
    decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
  ) {
    if let url = navigationAction.request.url?.absoluteString,
      let kind = VolnaVkAuth.classify(url)
    {
      decisionHandler(.cancel)
      handleCallback(url, kind: kind)
      return
    }
    decisionHandler(.allow)
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    if let current = webView.url?.absoluteString, current != lastHandledCallback {
      lastHandledCallback = nil
    }
  }

  func webView(
    _ webView: WKWebView,
    didFail navigation: WKNavigation!,
    withError error: Error
  ) {}

  func webView(
    _ webView: WKWebView,
    didFailProvisionalNavigation navigation: WKNavigation!,
    withError error: Error
  ) {}

  // MARK: - WKUIDelegate

  func webView(
    _ webView: WKWebView,
    createWebViewWith configuration: WKWebViewConfiguration,
    for navigationAction: WKNavigationAction,
    windowFeatures: WKWindowFeatures
  ) -> WKWebView? {
    if navigationAction.targetFrame == nil, let url = navigationAction.request.url {
      webView.load(URLRequest(url: url))
    }
    return nil
  }
}

/// Экран входа всегда тёмный — светлые часы и индикаторы батареи.
private final class VkAuthContainerController: UIViewController {
  override var preferredStatusBarStyle: UIStatusBarStyle {
    return .lightContent
  }
}
