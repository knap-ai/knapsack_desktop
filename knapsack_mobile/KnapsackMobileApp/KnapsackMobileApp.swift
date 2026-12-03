import SwiftUI

@main
struct KnapsackMobileApp: App {
  @AppStorage(MobileAPI.accountRevisionKey) private var accountRevision = ""

  var body: some Scene {
    WindowGroup {
      ContentView().id(accountRevision)
    }
  }
}
