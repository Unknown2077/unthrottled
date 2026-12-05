use std::sync::mpsc::Sender;

use futures_lite::StreamExt;
use thiserror::Error;
use zbus::fdo::PropertiesProxy;
use zbus::proxy::CacheProperties;
use zbus::{Connection, Proxy};

use crate::config::PowerSource;
use crate::daemon::DaemonEvent;
use crate::logger::Logger;

const UPOWER_SERVICE: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const LOGIN1_SERVICE: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";

#[derive(Debug, Error)]
pub enum DbusError {
    #[error("D-Bus error: {0}")]
    Zbus(#[from] zbus::Error),

    #[error("D-Bus FDO error: {0}")]
    Fdo(#[from] zbus::fdo::Error),
}

pub fn query_upower_on_battery() -> Result<bool, String> {
    futures_lite::future::block_on(async {
        let connection = Connection::system()
            .await
            .map_err(|err| err.to_string())?;
        let proxy: Proxy<'_> = zbus::proxy::Builder::new(&connection)
            .destination(UPOWER_SERVICE)
            .map_err(|err| err.to_string())?
            .path(UPOWER_PATH)
            .map_err(|err| err.to_string())?
            .interface(UPOWER_SERVICE)
            .map_err(|err| err.to_string())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .map_err(|err| err.to_string())?;
        proxy
            .get_property::<bool>("OnBattery")
            .await
            .map_err(|err| err.to_string())
    })
}

pub fn run_dbus_listener(
    resume_required: bool,
    listen_resume_if_available: bool,
    tx: Sender<DaemonEvent>,
    logger: &Logger,
) -> Result<(), DbusError> {
    futures_lite::future::block_on(run_dbus_listener_async(
        resume_required,
        listen_resume_if_available,
        tx,
        logger,
    ))
}

async fn run_dbus_listener_async(
    resume_required: bool,
    listen_resume_if_available: bool,
    tx: Sender<DaemonEvent>,
    logger: &Logger,
) -> Result<(), DbusError> {
    let connection = Connection::system().await?;

    let upower_props = PropertiesProxy::new(&connection, UPOWER_SERVICE, UPOWER_PATH).await?;
    let mut upower_stream = upower_props.receive_properties_changed().await?;

    let login1_stream = if resume_required || listen_resume_if_available {
        let login1 = Proxy::new(
            &connection,
            LOGIN1_SERVICE,
            LOGIN1_PATH,
            LOGIN1_MANAGER_INTERFACE,
        )
        .await?;
        match login1.introspect().await {
            Ok(_) => Some(login1.receive_signal("PrepareForSleep").await?),
            Err(zbus::fdo::Error::ServiceUnknown(_)) if !resume_required => {
                logger.warn("login1 is unavailable; resume-time reapplication is disabled.");
                None
            }
            Err(err) => return Err(DbusError::Fdo(err)),
        }
    } else {
        None
    };

    let upower_tx = tx.clone();
    let upower_future = async move {
        while let Some(signal) = upower_stream.next().await {
            if let Ok(args) = signal.args()
                && let Some(raw_val) = args.changed_properties().get("OnBattery")
                && let Ok(on_battery) = bool::try_from(raw_val)
            {
                let source = if on_battery {
                    PowerSource::Battery
                } else {
                    PowerSource::Ac
                };
                if upower_tx.send(DaemonEvent::PowerChanged(source)).is_err() {
                    break;
                }
            }
        }
    };

    let login1_tx = tx.clone();
    let login1_future = async move {
        if let Some(mut stream) = login1_stream {
            while let Some(msg) = stream.next().await {
                if let Ok(sleeping) = msg.body().deserialize::<bool>()
                    && !sleeping
                    && login1_tx.send(DaemonEvent::ResumedFromSleep).is_err()
                {
                    break;
                }
            }
        } else {
            std::future::pending::<()>().await;
        }
    };

    futures_lite::future::race(upower_future, login1_future).await;
    Ok(())
}
