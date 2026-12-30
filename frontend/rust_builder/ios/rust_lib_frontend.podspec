#
# To learn more about a Podspec see http://guides.cocoapods.org/syntax/podspec.html.
# Run `pod lib lint rust_lib_frontend.podspec` to validate before publishing.
#
# iOS-сборка Rust-ядра «Волны» через Cargokit (тот же приём, что и для
# Windows): podspec запускает build_pod.sh до компиляции Swift/ObjC и
# подключает собранную статическую библиотеку librust_lib_frontend.a.
#
Pod::Spec.new do |s|
  s.name             = 'rust_lib_frontend'
  s.version          = '0.0.1'
  s.summary          = 'Rust core of Volna for iOS.'
  s.description      = <<-DESC
Builds the Volna Rust backend (volna-core) as a static library and links it into the iOS runner.
                       DESC
  s.homepage         = 'https://example.invalid/volna'
  s.license          = { :type => 'PolyForm-Noncommercial-1.0.0' }
  s.author           = { 'Volna' => 'volna@example.invalid' }

  # Podspec does not support relative paths outside the pod, so Classes/
  # contains an empty forwarder C file that keeps CocoaPods happy.
  s.source           = { :path => '.' }
  s.source_files     = 'Classes/**/*'
  s.platform         = :ios, '15.0'

  s.script_phase = {
    :name => 'Build Rust library',
    # First argument is relative path to the `rust` folder, second is the name
    # of the Rust library. Cargokit кладёт .a в
    # $PODS_CONFIGURATION_BUILD_DIR/$PRODUCT_NAME; копируем в BUILT_PRODUCTS_DIR,
    # если Xcode использует для pod-цели другой каталог продуктов.
    :script => 'sh "$PODS_TARGET_SRCROOT/../cargokit/build_pod.sh" ../../rust rust_lib_frontend && mkdir -p "${BUILT_PRODUCTS_DIR}" && if [ "$PODS_CONFIGURATION_BUILD_DIR/$PRODUCT_NAME" != "$BUILT_PRODUCTS_DIR" ]; then cp "$PODS_CONFIGURATION_BUILD_DIR/$PRODUCT_NAME/librust_lib_frontend.a" "${BUILT_PRODUCTS_DIR}/librust_lib_frontend.a"; fi',
    :execution_position => :before_compile,
    :input_files => ['${BUILT_PRODUCTS_DIR}/cargokit_phony'],
    # Let Xcode know that the static library referenced in -force_load below is
    # created by this build step.
    :output_files => ["${BUILT_PRODUCTS_DIR}/librust_lib_frontend.a"],
  }
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES',
    # Flutter.framework does not contain a i386 slice.
    'EXCLUDED_ARCHS[sdk=iphonesimulator*]' => 'i386',
    'OTHER_LDFLAGS' => '-force_load ${BUILT_PRODUCTS_DIR}/librust_lib_frontend.a',
  }
  s.swift_version = '5.0'

  # primp/rustls и сетевой слой требуют системные фреймворки Apple.
  s.frameworks = 'Security', 'SystemConfiguration', 'CoreFoundation'
end
