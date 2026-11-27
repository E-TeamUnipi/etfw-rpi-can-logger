import SwiftUI

@main
struct CANLoggerApp: App {
    var body: some Scene {
        WindowGroup {
            WebScreen()
                .ignoresSafeArea()
                .background(Color("LaunchBackground"))
        }
    }
}
