use lazydb::{
    action::Action,
    app::App,
    commands::CommandId,
    model::{
        omni::{OmniItemAction, OmniItemId, OmniStep},
        text_input::TextInputEdit,
    },
    profile::import_connection_url,
};

#[test]
fn new_console_flow_cancels_without_creating_and_confirm_creates_named_console() {
    let mut app = App::new(Vec::new());
    let before = app.sql_editors.len();
    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Command(CommandId::NewConsole));
    app.update(Action::OmniConfirm);

    assert_eq!(app.sql_editors.len(), before);
    assert_eq!(app.omni.as_ref().unwrap().step, OmniStep::PickConnection);
    let unbound = app
        .omni
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|item| item.title == "No connection")
        .unwrap()
        .id
        .clone();
    app.omni.as_mut().unwrap().selected = Some(unbound);
    app.update(Action::OmniConfirm);
    assert_eq!(
        app.omni.as_ref().unwrap().step,
        OmniStep::NameConsole {
            profile_id: None,
            target: None,
        }
    );

    for character in "scratch".chars() {
        app.update(Action::OmniEdit(TextInputEdit::Insert(character)));
    }
    app.update(Action::OmniConfirm);

    assert!(app.omni.is_none());
    assert_eq!(app.sql_editors.len(), before + 1);
    assert_eq!(app.active_console().name, "scratch");
}

#[test]
fn new_console_flow_offers_no_connection_even_when_profiles_exist() {
    let profile = import_connection_url(":memory:", Some("configured"))
        .unwrap()
        .profile;
    let mut app = App::new(vec![profile]);
    app.update(Action::OpenOmni);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Command(CommandId::NewConsole));
    app.update(Action::OmniConfirm);

    let omni = app.omni.as_mut().unwrap();
    assert_eq!(omni.step, OmniStep::PickConnection);
    let unbound = omni
        .items
        .iter()
        .find(|item| item.title == "No connection")
        .unwrap();
    assert_eq!(unbound.action, OmniItemAction::CreateUnboundConsole);
    omni.selected = Some(unbound.id.clone());
    app.update(Action::OmniConfirm);

    assert_eq!(
        app.omni.as_ref().unwrap().step,
        OmniStep::NameConsole {
            profile_id: None,
            target: None,
        }
    );
    for character in "unbound".chars() {
        app.update(Action::OmniEdit(TextInputEdit::Insert(character)));
    }
    let commands = app.update(Action::OmniConfirm);

    assert!(app.omni.is_none());
    assert_eq!(app.active_console().name, "unbound");
    assert!(app.active_console().execution_target.is_none());
    assert!(
        commands
            .iter()
            .all(|command| !matches!(command, lazydb::action::Command::Connect { .. }))
    );
}

#[test]
fn a_new_console_honors_the_picked_or_scoped_connection_without_connecting() {
    use lazydb::{
        action::Command,
        model::{execution_target::ExecutionTarget, workspace::Focus},
    };
    for scoped in [false, true] {
        let first = import_connection_url(":memory:", Some("active"))
            .unwrap()
            .profile;
        let second = import_connection_url("mysql://localhost/orders", Some("archive"))
            .unwrap()
            .profile;
        let redis = import_connection_url("redis://localhost/0", Some("cache"))
            .unwrap()
            .profile;
        let target = ExecutionTarget::from_profile(&second);
        let mut app = App::new(vec![first.clone(), second.clone(), redis.clone()]);
        app.update(Action::NewConsole);
        app.active_console_mut().execution_target = Some(ExecutionTarget::from_profile(&first));
        app.focus = Focus::Editor;
        let original = app.active_console().id;
        app.update(Action::OpenOmni);
        if scoped {
            app.update(Action::OmniPaste("@archive".into()));
            app.update(Action::OmniConfirm);
            assert_eq!(app.omni.as_ref().unwrap().profile_scope, Some(second.id));
        }
        app.update(Action::OmniPaste(">new console".into()));
        app.update(Action::OmniConfirm);
        if !scoped {
            let omni = app.omni.as_ref().unwrap();
            assert_eq!(omni.step, OmniStep::PickConnection);
            assert!(
                !omni
                    .items
                    .iter()
                    .any(|i| i.id == OmniItemId::Profile(redis.id))
            );
            app.update(Action::OmniPaste("archive".into()));
            app.update(Action::OmniConfirm);
            app.update(Action::OmniCancel);
            let omni = app.omni.as_ref().unwrap();
            assert_eq!(omni.profile_scope, None);
            assert_eq!(omni.query(), "archive");
            assert_eq!(omni.selected, Some(OmniItemId::Profile(second.id)));
            app.update(Action::OmniConfirm);
        }
        assert_eq!(
            app.omni.as_ref().unwrap().step,
            OmniStep::NameConsole {
                profile_id: Some(second.id),
                target: Some(target.clone())
            }
        );
        app.update(Action::OmniPaste("report".into()));
        let commands = app.update(Action::OmniConfirm);
        assert!(matches!(
            commands.as_slice(),
            [Command::PersistWorkspace { .. }]
        ));
        assert_ne!(app.active_console().id, original);
        assert_eq!(app.active_console().execution_target, Some(target));
        assert_eq!(
            app.sql_editors
                .iter()
                .find(|r| r.id == app.active_console().id)
                .unwrap()
                .execution_target,
            app.active_console().execution_target
        );
    }
}

#[test]
fn new_console_never_substitutes_a_different_connection_when_the_target_disappears() {
    let profile = import_connection_url(":memory:", Some("picked"))
        .unwrap()
        .profile;
    let id = profile.id;
    let mut app = App::new(vec![
        profile,
        import_connection_url("duckdb::memory:", Some("other"))
            .unwrap()
            .profile,
    ]);
    let before = app.sql_editors.len();
    app.update(Action::OpenOmni);
    app.update(Action::OmniPaste(">new console".into()));
    app.update(Action::OmniConfirm);
    app.omni.as_mut().unwrap().selected = Some(OmniItemId::Profile(id));
    app.update(Action::OmniConfirm);
    app.profiles.retain(|p| p.id != id);
    assert!(app.update(Action::OmniConfirm).is_empty());
    assert_eq!(app.sql_editors.len(), before);
    assert!(app.omni.as_ref().unwrap().status.is_some());
}

#[test]
fn escape_returns_from_object_action_step_before_closing_omni() {
    let mut app = App::new(Vec::new());
    app.update(Action::OpenOmni);
    app.omni
        .as_mut()
        .unwrap()
        .push_step(lazydb::model::omni::OmniStep::PickConnection);
    app.update(Action::OmniCancel);

    assert!(app.omni.is_some());
    assert_eq!(
        app.omni.as_ref().unwrap().step,
        lazydb::model::omni::OmniStep::Root
    );
    app.update(Action::OmniCancel);
    assert!(app.omni.is_none());
}
