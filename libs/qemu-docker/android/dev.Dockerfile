# ============================================================================
# Development Dockerfile - builds from libs/ directory with local sources
# Build command: docker build -f qemu-docker/android/dev.Dockerfile -t cua-qemu-android:dev .
# ============================================================================

# ============================================================================
# Stage 1: Build wallpaper-manager APK
# ============================================================================
FROM eclipse-temurin:17-jdk AS builder

RUN apt-get update && apt-get install -y wget unzip dos2unix && \
    mkdir -p /opt/android-sdk/cmdline-tools && \
    cd /opt/android-sdk/cmdline-tools && \
    wget -q https://dl.google.com/android/repository/commandlinetools-linux-9477386_latest.zip && \
    echo "bd1aa17c7ef10066949c88dc6c9c8d536be27f992a1f3b5a584f9bd2ba5646a0  commandlinetools-linux-9477386_latest.zip" | sha256sum -c - && \
    unzip commandlinetools-linux-9477386_latest.zip && \
    rm commandlinetools-linux-9477386_latest.zip && \
    mv cmdline-tools latest

ENV ANDROID_HOME=/opt/android-sdk
ENV PATH="${ANDROID_HOME}/cmdline-tools/latest/bin:${ANDROID_HOME}/platform-tools:${PATH}"

RUN yes | sdkmanager --licenses && \
    sdkmanager "platforms;android-30" "build-tools;30.0.3"

COPY qemu-docker/android/src/wallpaper-manager /build/wallpaper-manager
WORKDIR /build/wallpaper-manager

RUN curl -fsSL -o gradle/wrapper/gradle-wrapper.jar \
    https://raw.githubusercontent.com/gradle/gradle/v7.6.0/gradle/wrapper/gradle-wrapper.jar && \
    echo "c5a643cf80162e665cc228f7b16f343fef868e47d3a4836f62e18b7e17ac018a  gradle/wrapper/gradle-wrapper.jar" | sha256sum -c - && \
    dos2unix gradlew && \
    chmod +x gradlew

RUN ./gradlew assembleDebug --no-daemon

# ============================================================================
# Stage 2: Runtime image with the Android emulator (driven over ADB)
# ============================================================================
FROM budtmo/docker-android:emulator_11.0

USER root

# Set environment variable to identify this as Cua Android container
ENV IS_CUA_ANDROID=true

# Copy wallpaper-manager APK from builder stage
COPY --from=builder /build/wallpaper-manager/app/build/outputs/apk/debug/app-debug.apk /opt/apks/wallpaper-manager.apk

COPY qemu-docker/android/src/entry.sh /usr/local/bin/entry.sh
RUN chmod +x /usr/local/bin/entry.sh

# No in-guest daemon on Android: clients drive the emulator over ADB. adb also
# lists an emulator it cannot use, as "offline" or "unauthorized".
HEALTHCHECK --interval=30s --timeout=10s --start-period=120s --retries=3 \
    CMD adb devices | grep -Eq '^emulator-[0-9]+[[:space:]]+device$' || exit 1

# Switch back to androidusr user (as per base image)
USER 1300:1301

WORKDIR /home/androidusr

ENTRYPOINT ["/usr/local/bin/entry.sh"]
