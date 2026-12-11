use std::cell::{Cell, RefCell};
use std::io::Read;
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;
use gtk::glib;

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";

struct PortalSession {
    proxy: gio::DBusProxy,
    connection: gio::DBusConnection,
    handle: String,
    activated_subscription: Option<gio::SignalSubscription>,
    generation: u64,
    ready: bool,
}

type SharedSession = Rc<RefCell<Option<PortalSession>>>;
type SharedRequests = Rc<RefCell<Vec<(String, gio::SignalSubscription)>>>;
type RequestResponseCallback = Rc<RefCell<Option<Box<dyn FnOnce(u32, glib::Variant)>>>>;

fn unique_handle_token(prefix: &str) -> std::io::Result<String> {
    let mut random = [0_u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("");
    Ok(format!("{prefix}_{suffix}"))
}

fn portal_proxy() -> Result<gio::DBusProxy, glib::Error> {
    gio::DBusProxy::for_bus_sync(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        PORTAL_BUS,
        PORTAL_PATH,
        PORTAL_INTERFACE,
        None::<&gio::Cancellable>,
    )
}

fn options(entries: &[(&str, &str)]) -> glib::Variant {
    let dictionary = glib::VariantDict::new(None);
    for (key, value) in entries {
        dictionary.insert(key, *value);
    }
    dictionary.end()
}

fn object_path(value: &glib::Variant) -> Option<String> {
    value
        .get::<glib::variant::ObjectPath>()
        .map(|path| path.to_string())
}

fn session_handle(value: &glib::Variant) -> Option<String> {
    let handle = value.get::<String>()?;
    glib::variant::ObjectPath::try_from(handle.clone()).ok()?;
    Some(handle)
}

fn session_object_path(handle: &str) -> glib::variant::ObjectPath {
    glib::variant::ObjectPath::try_from(handle.to_owned())
        .expect("the portal session handle was already validated")
}

fn bind_shortcuts_parameters(handle: &str, request_options: glib::Variant) -> glib::Variant {
    glib::Variant::tuple_from_iter([
        session_object_path(handle).to_variant(),
        shortcut_list(),
        "".to_variant(),
        request_options,
    ])
}

fn configure_shortcuts_parameters(handle: &str) -> glib::Variant {
    glib::Variant::tuple_from_iter([
        session_object_path(handle).to_variant(),
        "".to_variant(),
        options(&[]),
    ])
}

fn shortcut_list() -> glib::Variant {
    let element_type = glib::VariantTy::new("(sa{sv})").expect("shortcut element type is valid");
    let shortcuts = [
        ("play", "Play", "XF86AudioPlay"),
        ("pause", "Pause", "XF86AudioPause"),
        ("stop", "Stop", "XF86AudioStop"),
        ("next", "Next track", "XF86AudioNext"),
        ("previous", "Previous track", "XF86AudioPrev"),
        ("quit", "Quit Neyva", "CTRL+ALT+q"),
    ]
    .into_iter()
    .map(|(id, description, trigger)| {
        let properties = glib::VariantDict::new(None);
        properties.insert("description", description);
        properties.insert("preferred_trigger", trigger);
        glib::Variant::tuple_from_iter([id.to_variant(), properties.end()])
    });

    glib::Variant::array_from_iter_with_type(element_type, shortcuts)
}

fn portal_request_path(sender_unique_name: &str, token: &str) -> Option<String> {
    let sender = sender_unique_name.strip_prefix(':')?;
    if sender.is_empty() || token.is_empty() {
        return None;
    }
    Some(format!(
        "{PORTAL_PATH}/request/{}/{token}",
        sender.replace('.', "_")
    ))
}

fn request_object_path(connection: &gio::DBusConnection, token: &str) -> Option<String> {
    portal_request_path(connection.unique_name()?.as_ref(), token)
}

fn request_response_callback(
    callback: impl FnOnce(u32, glib::Variant) + 'static,
) -> RequestResponseCallback {
    Rc::new(RefCell::new(Some(Box::new(callback))))
}

fn subscribe_request(
    connection: &gio::DBusConnection,
    request_path: &str,
    subscriptions: SharedRequests,
    callback: RequestResponseCallback,
) {
    let request_path = request_path.to_owned();
    let callback_path = request_path.clone();
    let callback_subscriptions = Rc::clone(&subscriptions);

    let subscription = connection.subscribe_to_signal(
        Some(PORTAL_BUS),
        Some(REQUEST_INTERFACE),
        Some("Response"),
        Some(&request_path),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let parameters = signal.parameters.clone();
            let response = parameters.child_value(0).get::<u32>().unwrap_or(2);
            let results = parameters.child_value(1);

            if let Some(callback) = callback.borrow_mut().take() {
                callback(response, results);
            }

            callback_subscriptions
                .borrow_mut()
                .retain(|(registered_path, _)| registered_path != &callback_path);
        },
    );

    subscriptions
        .borrow_mut()
        .push((request_path, subscription));
}

fn unsubscribe_request(subscriptions: &SharedRequests, request_path: &str) {
    subscriptions
        .borrow_mut()
        .retain(|(registered_path, _)| registered_path != request_path);
}

fn clear_request_subscriptions(subscriptions: &SharedRequests) {
    subscriptions.borrow_mut().clear();
}

fn close_session(session: PortalSession) {
    drop(session.activated_subscription);

    let session_proxy = match gio::DBusProxy::new_sync(
        &session.connection,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        Some(PORTAL_BUS),
        &session.handle,
        SESSION_INTERFACE,
        None::<&gio::Cancellable>,
    ) {
        Ok(proxy) => proxy,
        Err(error) => {
            tracing::debug!(%error, "Could not connect to the shortcut session");
            return;
        }
    };

    glib::MainContext::default().spawn_local(async move {
        if let Err(error) = session_proxy
            .call_future("Close", None, gio::DBusCallFlags::NONE, -1)
            .await
        {
            tracing::debug!(%error, "Could not close the global shortcut session");
        }
    });
}

fn fail_current_session(
    state: &SharedSession,
    creating: &Cell<bool>,
    generation: &Cell<u64>,
    token: u64,
) {
    if generation.get() != token {
        return;
    }

    creating.set(false);
    let session = {
        let mut state = state.borrow_mut();
        if state
            .as_ref()
            .is_some_and(|session| session.generation == token)
        {
            state.take()
        } else {
            None
        }
    };

    if let Some(session) = session {
        close_session(session);
    }
}

fn start_session(
    application: &adw::Application,
    state: SharedSession,
    creating: Rc<Cell<bool>>,
    generation: Rc<Cell<u64>>,
    subscriptions: SharedRequests,
) {
    if state.borrow().is_some() || creating.replace(true) {
        return;
    }

    let token = generation.get().wrapping_add(1);
    generation.set(token);
    let application = application.downgrade();

    let proxy = match portal_proxy() {
        Ok(proxy) => proxy,
        Err(error) => {
            creating.set(false);
            tracing::warn!(%error, "Global shortcuts are unavailable on this desktop");
            return;
        }
    };

    let connection = proxy.connection();
    let request_handle_token = match unique_handle_token("neyva_create") {
        Ok(token) => token,
        Err(error) => {
            creating.set(false);
            tracing::warn!(%error, "Could not generate a unique portal request token");
            return;
        }
    };
    let session_handle_token = match unique_handle_token("neyva_session") {
        Ok(token) => token,
        Err(error) => {
            creating.set(false);
            tracing::warn!(%error, "Could not generate a unique portal session token");
            return;
        }
    };
    let request_options = options(&[
        ("handle_token", request_handle_token.as_str()),
        ("session_handle_token", session_handle_token.as_str()),
    ]);
    let request_parameters = glib::Variant::tuple_from_iter([request_options]);

    glib::MainContext::default().spawn_local(async move {
        let Some(request_path) = request_object_path(&connection, &request_handle_token) else {
            fail_current_session(&state, &creating, &generation, token);
            tracing::warn!("Could not determine the global shortcut request path");
            return;
        };

        let response_proxy = proxy.clone();
        let response_connection = connection.clone();
        let response_application = application.clone();
        let response_state = Rc::clone(&state);
        let response_creating = Rc::clone(&creating);
        let response_generation = Rc::clone(&generation);
        let response_subscriptions = Rc::clone(&subscriptions);

        let response_callback = request_response_callback(move |response, results| {
            if response != 0 {
                fail_current_session(
                    &response_state,
                    &response_creating,
                    &response_generation,
                    token,
                );
                tracing::info!(response, "Global shortcut setup was not accepted");
                return;
            }

            let result_dictionary = glib::VariantDict::new(Some(&results));
            let Some(handle) = result_dictionary
                .lookup_value("session_handle", None)
                .and_then(|value| session_handle(&value))
            else {
                fail_current_session(
                    &response_state,
                    &response_creating,
                    &response_generation,
                    token,
                );
                tracing::warn!("Invalid global shortcut session path");
                return;
            };

            if response_generation.get() != token {
                let temporary_session = PortalSession {
                    proxy: response_proxy.clone(),
                    connection: response_connection.clone(),
                    handle,
                    activated_subscription: None,
                    generation: token,
                    ready: false,
                };
                close_session(temporary_session);
                return;
            }

            let activated_application = response_application.clone();
            let activated_handle = handle.clone();
            let activated_subscription = response_connection.subscribe_to_signal(
                Some(PORTAL_BUS),
                Some(PORTAL_INTERFACE),
                Some("Activated"),
                Some(PORTAL_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    let parameters = signal.parameters.clone();
                    let session = object_path(&parameters.child_value(0));
                    if session.as_deref() != Some(activated_handle.as_str()) {
                        return;
                    }
                    let Some(shortcut_id) = parameters.child_value(1).get::<String>() else {
                        return;
                    };
                    if let Some(application) = activated_application.upgrade() {
                        application.activate_action(&shortcut_id, None);
                    }
                },
            );

            *response_state.borrow_mut() = Some(PortalSession {
                proxy: response_proxy.clone(),
                connection: response_connection.clone(),
                handle: handle.clone(),
                activated_subscription: Some(activated_subscription),
                generation: token,
                ready: false,
                });

                let bind_proxy = response_proxy.clone();
                let bind_connection = response_connection.clone();
                let bind_state = Rc::clone(&response_state);
                let bind_creating = Rc::clone(&response_creating);
                let bind_generation = Rc::clone(&response_generation);
                let bind_subscriptions = Rc::clone(&response_subscriptions);
                glib::MainContext::default().spawn_local(async move {
                    let bind_handle_token = match unique_handle_token("neyva_bind") {
                        Ok(token) => token,
                        Err(error) => {
                            fail_current_session(
                                &bind_state,
                                &bind_creating,
                                &bind_generation,
                                token,
                            );
                            tracing::warn!(%error, "Could not generate a shortcut token");
                            return;
                        }
                    };
                    let bind_options = options(&[("handle_token", bind_handle_token.as_str())]);
                    let parameters = bind_shortcuts_parameters(&handle, bind_options);
                    let Some(request_path) =
                        request_object_path(&bind_connection, &bind_handle_token)
                    else {
                        fail_current_session(&bind_state, &bind_creating, &bind_generation, token);
                        tracing::warn!("Could not determine the shortcut registration request path");
                        return;
                    };

                    let callback_state = Rc::clone(&bind_state);
                    let callback_creating = Rc::clone(&bind_creating);
                    let callback_generation = Rc::clone(&bind_generation);
                    let bind_response_callback = request_response_callback(move |response, _| {
                        if callback_generation.get() != token {
                            return;
                        }

                        if response == 0 {
                            let mut state = callback_state.borrow_mut();
                            if let Some(session) =
                                state.as_mut().filter(|session| session.generation == token)
                            {
                                session.ready = true;
                                callback_creating.set(false);
                                tracing::info!("Global shortcuts are ready");
                            }
                        } else {
                            tracing::warn!(response, "Desktop rejected global shortcuts");
                            fail_current_session(
                                &callback_state,
                                &callback_creating,
                                &callback_generation,
                                token,
                            );
                        }
                    });
                    subscribe_request(
                        &bind_connection,
                        &request_path,
                        Rc::clone(&bind_subscriptions),
                        Rc::clone(&bind_response_callback),
                    );

                    let reply = match bind_proxy
                        .call_future(
                            "BindShortcuts",
                            Some(&parameters),
                            gio::DBusCallFlags::NONE,
                            -1,
                        )
                        .await
                    {
                        Ok(reply) => reply,
                        Err(error) => {
                            unsubscribe_request(&bind_subscriptions, &request_path);
                            fail_current_session(
                                &bind_state,
                                &bind_creating,
                                &bind_generation,
                                token,
                            );
                            tracing::warn!(%error, "Could not register global shortcuts");
                            return;
                        }
                    };

                    let Some(returned_request_path) = object_path(&reply.child_value(0)) else {
                        unsubscribe_request(&bind_subscriptions, &request_path);
                        fail_current_session(&bind_state, &bind_creating, &bind_generation, token);
                        tracing::warn!("Invalid shortcut registration request path");
                        return;
                    };
                    if bind_generation.get() != token {
                        unsubscribe_request(&bind_subscriptions, &request_path);
                        return;
                    }

                    if returned_request_path != request_path {
                        unsubscribe_request(&bind_subscriptions, &request_path);
                        tracing::debug!(
                            expected = %request_path,
                            actual = %returned_request_path,
                            "The desktop returned a legacy shortcut registration request path; updating the signal subscription"
                        );
                        subscribe_request(
                            &bind_connection,
                            &returned_request_path,
                            bind_subscriptions,
                            bind_response_callback,
                        );
                    }
                });
        });
        subscribe_request(
            &connection,
            &request_path,
            Rc::clone(&subscriptions),
            Rc::clone(&response_callback),
        );

        let reply = match proxy
            .call_future(
                "CreateSession",
                Some(&request_parameters),
                gio::DBusCallFlags::NONE,
                -1,
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                unsubscribe_request(&subscriptions, &request_path);
                fail_current_session(&state, &creating, &generation, token);
                tracing::warn!(%error, "Could not create a global shortcut session");
                return;
            }
        };

        let Some(returned_request_path) = object_path(&reply.child_value(0)) else {
            unsubscribe_request(&subscriptions, &request_path);
            fail_current_session(&state, &creating, &generation, token);
            tracing::warn!("The desktop returned an invalid global shortcut request path");
            return;
        };
        if returned_request_path != request_path {
            unsubscribe_request(&subscriptions, &request_path);
            tracing::debug!(
                expected = %request_path,
                actual = %returned_request_path,
                "The desktop returned a legacy global shortcut request path; updating the signal subscription"
            );
            subscribe_request(
                &connection,
                &returned_request_path,
                Rc::clone(&subscriptions),
                response_callback,
            );
        }
    });
}

fn configure_session(state: &SharedSession) {
    let Some((proxy, handle)) = state
        .borrow()
        .as_ref()
        .filter(|session| session.ready)
        .map(|session| (session.proxy.clone(), session.handle.clone()))
    else {
        tracing::debug!("No active global shortcut session is ready to configure");
        return;
    };

    let parameters = configure_shortcuts_parameters(&handle);
    glib::MainContext::default().spawn_local(async move {
        if let Err(error) = proxy
            .call_future(
                "ConfigureShortcuts",
                Some(&parameters),
                gio::DBusCallFlags::NONE,
                -1,
            )
            .await
        {
            tracing::warn!(%error, "The desktop could not open shortcut settings");
        }
    });
}

pub fn install(application: &adw::Application, enabled: bool) {
    let state = Rc::new(RefCell::new(None::<PortalSession>));
    let creating = Rc::new(Cell::new(false));
    let generation = Rc::new(Cell::new(0_u64));
    let subscriptions = Rc::new(RefCell::new(Vec::new()));

    let configure = gio::SimpleAction::new("configure-global-shortcuts", None);
    let configure_state = Rc::clone(&state);
    configure.connect_activate(move |_, _| configure_session(&configure_state));
    application.add_action(&configure);

    let enable = gio::SimpleAction::new("enable-global-shortcuts", None);
    let enable_application = application.downgrade();
    let enable_state = Rc::clone(&state);
    let enable_creating = Rc::clone(&creating);
    let enable_generation = Rc::clone(&generation);
    let enable_subscriptions = Rc::clone(&subscriptions);
    enable.connect_activate(move |_, _| {
        let Some(application) = enable_application.upgrade() else {
            return;
        };
        start_session(
            &application,
            Rc::clone(&enable_state),
            Rc::clone(&enable_creating),
            Rc::clone(&enable_generation),
            Rc::clone(&enable_subscriptions),
        );
    });
    application.add_action(&enable);

    let disable = gio::SimpleAction::new("disable-global-shortcuts", None);
    let disable_state = Rc::clone(&state);
    let disable_generation = Rc::clone(&generation);
    let disable_creating = Rc::clone(&creating);
    disable.connect_activate(move |_, _| {
        disable_generation.set(disable_generation.get().wrapping_add(1));
        disable_creating.set(false);
        if let Some(session) = disable_state.borrow_mut().take() {
            close_session(session);
        }
    });
    application.add_action(&disable);

    let shutdown_state = Rc::clone(&state);
    let shutdown_generation = Rc::clone(&generation);
    let shutdown_creating = Rc::clone(&creating);
    let shutdown_subscriptions = Rc::clone(&subscriptions);
    application.connect_shutdown(move |_| {
        shutdown_generation.set(shutdown_generation.get().wrapping_add(1));
        shutdown_creating.set(false);
        clear_request_subscriptions(&shutdown_subscriptions);
        if let Some(session) = shutdown_state.borrow_mut().take() {
            close_session(session);
        }
    });

    if enabled {
        start_session(application, state, creating, generation, subscriptions);
    }
}

#[cfg(test)]
mod tests {
    use gtk::glib;
    use gtk::glib::variant::ToVariant;

    use super::{
        bind_shortcuts_parameters, configure_shortcuts_parameters, object_path, options,
        portal_request_path, session_handle, shortcut_list, unique_handle_token,
    };

    #[test]
    fn portal_handle_tokens_are_unique_path_elements() -> std::io::Result<()> {
        let first = unique_handle_token("neyva")?;
        let second = unique_handle_token("neyva")?;
        assert_ne!(first, second);
        assert!(first.starts_with("neyva_"));
        assert_eq!(first.len(), 38);
        assert!(
            first
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || byte == b'_' })
        );
        Ok(())
    }

    #[test]
    fn portal_request_paths_are_derived_from_the_unique_bus_name_and_token() {
        assert_eq!(
            portal_request_path(":1.42", "neyva_request"),
            Some("/org/freedesktop/portal/desktop/request/1_42/neyva_request".to_owned())
        );
        assert_eq!(portal_request_path("1.42", "neyva_request"), None);
        assert_eq!(portal_request_path(":1.42", ""), None);
    }

    #[test]
    fn portal_object_paths_are_decoded_as_object_paths() {
        let path = glib::variant::ObjectPath::try_from(
            "/org/freedesktop/portal/desktop/request/1_42/neyva",
        )
        .unwrap();
        let value = path.to_variant();
        assert_eq!(
            object_path(&value).as_deref(),
            Some("/org/freedesktop/portal/desktop/request/1_42/neyva")
        );
    }

    #[test]
    fn portal_session_handles_decode_the_legacy_string_signature() {
        let value = "/org/freedesktop/portal/desktop/session/1_42/neyva".to_variant();
        assert_eq!(
            session_handle(&value).as_deref(),
            Some("/org/freedesktop/portal/desktop/session/1_42/neyva")
        );
    }

    #[test]
    fn portal_session_handles_reject_invalid_object_paths() {
        assert_eq!(session_handle(&"not/a/valid/path".to_variant()), None);
    }

    #[test]
    fn bind_shortcuts_uses_the_portal_object_path_signature() {
        let parameters = bind_shortcuts_parameters(
            "/org/freedesktop/portal/desktop/session/1_42/neyva",
            options(&[]),
        );
        assert_eq!(parameters.type_().as_str(), "(oa(sa{sv})sa{sv})");
    }

    #[test]
    fn configure_shortcuts_uses_the_portal_object_path_signature() {
        let parameters =
            configure_shortcuts_parameters("/org/freedesktop/portal/desktop/session/1_42/neyva");
        assert_eq!(parameters.type_().as_str(), "(osa{sv})");
    }

    #[test]
    fn global_shortcut_list_uses_the_portal_signature() {
        let shortcuts = shortcut_list();
        assert_eq!(shortcuts.type_().as_str(), "a(sa{sv})");
        assert_eq!(shortcuts.n_children(), 6);
    }
}
