//! KDE's RemoteDesktop backend calls the well-known name that the input
//! bridge owns. Relay its EIS methods only to this session's virtual KWin.
use crate::KWinEisProxy;
use zbus::{Connection, fdo, message::Header, zvariant::OwnedFd};

const BACKEND: &str = "org.freedesktop.impl.portal.desktop.kde";

struct PortalEis {
    compositor: String,
}

pub(super) async fn register(bus: &Connection, compositor: &str) -> zbus::Result<()> {
    bus.object_server()
        .at(
            "/org/kde/KWin/EIS/RemoteDesktop",
            PortalEis {
                compositor: compositor.to_owned(),
            },
        )
        .await?;
    Ok(())
}

impl PortalEis {
    async fn target<'a>(
        &'a self,
        bus: &'a Connection,
        header: &Header<'_>,
    ) -> fdo::Result<KWinEisProxy<'a>> {
        let denied =
            || fdo::Error::AccessDenied("only the session KDE portal may request EIS".into());
        let caller = header.sender().ok_or_else(denied)?;
        let owner = fdo::DBusProxy::new(bus)
            .await?
            .get_name_owner(BACKEND.try_into().map_err(|_| denied())?)
            .await
            .map_err(|_| denied())?;
        if caller.as_str() != owner.as_str() {
            return Err(denied());
        }
        // This connection is distinct from kwin-mcp's input connection.
        Ok(KWinEisProxy::builder(bus)
            .destination(self.compositor.as_str())?
            .build()
            .await?)
    }
}

#[zbus::interface(name = "org.kde.KWin.EIS.RemoteDesktop")]
impl PortalEis {
    #[zbus(name = "connectToEIS", out_args("fd", "cookie"))]
    async fn connect_to_eis(
        &self,
        capabilities: i32,
        #[zbus(connection)] bus: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<(OwnedFd, i32)> {
        Ok(self
            .target(bus, &header)
            .await?
            .connect_to_eis(capabilities)
            .await?)
    }

    #[zbus(name = "disconnect")]
    async fn disconnect(
        &self,
        cookie: i32,
        #[zbus(connection)] bus: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        Ok(self.target(bus, &header).await?.disconnect(cookie).await?)
    }
}
