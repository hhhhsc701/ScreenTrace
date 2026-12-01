import AppKit
import Darwin

let running = NSRunningApplication.runningApplications(withBundleIdentifier: "io.screentrace.desktop")
    .filter { !$0.isTerminated }
guard !running.isEmpty else { exit(EXIT_SUCCESS) }

for app in running {
    guard app.terminate() || app.isTerminated else {
        fputs("Could not ask ScreenTrace to quit.\n", stderr)
        exit(EXIT_FAILURE)
    }
}

let deadline = ProcessInfo.processInfo.systemUptime + 30
while running.contains(where: { !$0.isTerminated }) {
    guard ProcessInfo.processInfo.systemUptime < deadline else {
        fputs("ScreenTrace is still running. Close it and retry the update.\n", stderr)
        exit(EXIT_FAILURE)
    }
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.1))
}
print("stopped")
