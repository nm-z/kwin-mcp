# Virtual desktop portals

Use a private `session_start` desktop with the viewer closed and a native
Wayland window with a text field and a non-focusable button. This check
needs the KDE backend, xdg-desktop-portal, PipeWire and an EIS-capable client.

1. Launch a command through `launch_app` with `expect_window=false`. Record
   the default bus address and the owner of `org.kde.kwalletd6`.
2. Launch the client with `desktop_portals=true`. Confirm its session bus
   is `unix:path=$XDG_RUNTIME_DIR/bus` inside the private desktop. Introspect
   `org.freedesktop.portal.Desktop` at `/org/freedesktop/portal/desktop`.
   Both ScreenCast and RemoteDesktop should be present. A direct
   `connectToEIS` call on `org.kde.KWin` from a normal client should fail.
3. Create a RemoteDesktop session, select keyboard and pointer, select a
   monitor through ScreenCast, then start the session. Verify the permission
   prompt appears inside the isolated desktop. Deny the first request and
   check that the client receives no input or video channel.
4. Repeat, granting only the test client permission on the virtual display.
   Use the handle returned by ConnectToEIS to click the button and type into
   the focused field. Verify the application received both events. Read a
   frame using OpenPipeWireRemote and compare its size and contents to a
   screenshot of the virtual desktop. Close the portal session.
5. Start a normal launch and check the original bus and KWallet still answer.
   Repeat the portal check after an in-place server reload with the same
   desktop. Stop the desktop and confirm its bus and PipeWire sockets are gone.
