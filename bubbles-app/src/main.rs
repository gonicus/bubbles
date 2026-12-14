mod agent;
mod apps;
mod preferences;
mod config;
mod vm;

use relm4::adw::prelude::*;
use gtk::gio::SubprocessFlags;
use gtk::prelude::{BoxExt, ButtonExt, GtkWindowExt};
use relm4::prelude::{AsyncFactoryComponent, AsyncFactoryVecDeque};
use relm4::{
    AsyncFactorySender, Component, ComponentController, ComponentParts, ComponentSender,
    Controller, MessageBroker, RelmApp, SimpleComponent, spawn
};
use relm4::factory::DynamicIndex;
use std::{fs, ffi::OsStr};

use agent::{agent_request, Agent};
use config::{get_data_dir, vm_dir};
use vm::{create_vm, spawn_vm, SpawnedVm};

use apps::{exports, launcher, AppsDialog, AppsMsg};
use preferences::{BubbleSettingsDialog, BubbleSettingsMsg, BubbleSettingsOutput};



pub const APP_ID: &str = "de.gonicus.bubbles";

struct CreateBubbleDialog {
}

struct WarnCloseDialog {
    root_dialog: relm4::adw::Dialog,
}

#[derive(PartialEq, Debug, Clone)]
enum ImageStatus {
    NotPresent,
    Downloading,
    Present,
}

fn determine_download_status() -> ImageStatus {
    let images_dir = get_data_dir().join("images");
    fs::create_dir_all(&images_dir).expect("directory to exist or be created");

    if images_dir.join("debian-13/disk.img").exists() {
        ImageStatus::Present
    } else {
        ImageStatus::NotPresent
    }
}

// Launcher ids embed the name as it is; see exports::desktop_file_id.
fn is_valid_bubble_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

// Pinned VM image release. Bump both when publishing a new vm-image-* release:
// VM_IMAGE_SHA256 is the sha256 of the release's disk.tar.gz asset.
const VM_IMAGE_TAG: &str = "vm-image-v1.1.1";
const VM_IMAGE_SHA256: &str = "9260bd77a77e69afbfa1e003978b9089dbfb93a15b2b0e32c9e6137de85806b8";

// Run a subprocess to completion, returning an error instead of panicking so
// download failures can be surfaced without leaving the UI stuck.
async fn run_checked(argv: &[&OsStr], flags: SubprocessFlags) -> Result<(), String> {
    let name = argv.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let proc = gtk::gio::Subprocess::newv(argv, flags)
        .map_err(|e| format!("failed to start {name}: {e}"))?;
    proc.wait_future().await
        .map_err(|e| format!("{name} did not complete: {e}"))?;
    if proc.is_successful() {
        Ok(())
    } else {
        Err(format!("{name} exited with a non-zero status"))
    }
}

async fn download_image() {
    let target_dir = get_data_dir().join("images/debian-13");
    let tarball_path = target_dir.join("disk.tar.gz");
    let checkfile_path = target_dir.join("disk.tar.gz.sha256");
    let raw_path = target_dir.join("disk.img");

    let result: Result<(), String> = async {
        tokio::fs::create_dir_all(&target_dir).await
            .map_err(|e| format!("could not create image directory: {e}"))?;

        let url = format!(
            "https://github.com/gonicus/bubbles/releases/download/{}/disk.tar.gz",
            VM_IMAGE_TAG,
        );

        // Step 1: download the release tarball. curl and tar are provided by the
        // Flatpak runtime; --share=network is already granted, so this runs
        // inside the sandbox without flatpak-spawn.
        run_checked(&[
            OsStr::new("curl"),
            OsStr::new("-L"),
            OsStr::new("--fail"),
            OsStr::new("-o"),
            tarball_path.as_os_str(),
            OsStr::new(url.as_str()),
        ], SubprocessFlags::empty()).await?;

        // Step 2: verify integrity against the pinned checksum before extracting.
        tokio::fs::write(
            &checkfile_path,
            format!("{}  {}\n", VM_IMAGE_SHA256, tarball_path.display()),
        ).await.map_err(|e| format!("could not write checksum file: {e}"))?;
        run_checked(&[
            OsStr::new("sha256sum"),
            OsStr::new("-c"),
            checkfile_path.as_os_str(),
        ], SubprocessFlags::STDOUT_SILENCE).await?;

        // Step 3: extract disk.img, vmlinuz and initrd.img into the target dir.
        run_checked(&[
            OsStr::new("tar"),
            OsStr::new("-xzf"),
            tarball_path.as_os_str(),
            OsStr::new("-C"),
            target_dir.as_os_str(),
        ], SubprocessFlags::empty()).await?;

        Ok(())
    }.await;

    // Best-effort cleanup of intermediates; on failure also drop any partial
    // disk image so it isn't later misread as "Ready".
    tokio::fs::remove_file(&tarball_path).await.ok();
    tokio::fs::remove_file(&checkfile_path).await.ok();
    if let Err(e) = result {
        eprintln!("image download failed: {e}");
        tokio::fs::remove_file(&raw_path).await.ok();
    }
}

#[derive(PartialEq, Debug, Clone)]
enum WarnCloseDialogMsg {
    Ack,
}

#[relm4::component]
impl SimpleComponent for WarnCloseDialog {
    type Init = ();
    type Input = WarnCloseDialogMsg;
    type Output = AppMsg;

    view! {
        dialog = relm4::adw::Dialog {
            set_size_request: (400, 200),
            #[wrap(Some)]
            set_child = &relm4::adw::StatusPage {
                set_icon_name: Some("computer-fail-symbolic"),
                set_title: "Processes still running",
                set_description: Some("Please stop all running downloads and bubbles, first"),
                #[wrap(Some)]
                set_child = &gtk::Button {
                    set_label: "OK",
                    connect_clicked => WarnCloseDialogMsg::Ack,
                }
            },
        }
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        _sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let model = WarnCloseDialog { root_dialog: root.clone() };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>) {
        match msg {
            WarnCloseDialogMsg::Ack => {
                self.root_dialog.close();
            }
        }
    }
}

#[relm4::component]
impl SimpleComponent for CreateBubbleDialog {
    type Init = ();
    type Input = ();
    type Output = AppMsg;

    view! {
        dialog = relm4::adw::Dialog {
            set_presentation_mode: relm4::adw::DialogPresentationMode::BottomSheet,
            #[wrap(Some)]
            set_child = &relm4::adw::StatusPage {
                set_icon_name: Some("window-new-symbolic"),
                set_title: "Create new Bubble",
                set_description: Some("Enter name and confirm with ENTER (alphanumeric and hyphens only)"),
                #[wrap(Some)]
                set_child = &gtk::Entry {
                    connect_changed => move |entry| {
                        if is_valid_bubble_name(&entry.text()) {
                            entry.remove_css_class("error");
                        } else {
                            entry.add_css_class("error");
                        }
                    },
                    connect_activate[sender] => move |entry| {
                        let name: String = entry.text().into();
                        if !is_valid_bubble_name(&name) {
                            return;
                        }
                        sender.output(AppMsg::CreateNewBubble(name)).unwrap();
                        entry.buffer().delete_text(0, None);
                        sender.output(AppMsg::HideBubbleCreationDialog).unwrap();
                    }
                },
            },
        }
    }

    fn init(
        _init: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let model = CreateBubbleDialog { };
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }

    fn update(&mut self, _msg: Self::Input, _sender: ComponentSender<Self>) {}
}

struct App {
    vms: AsyncFactoryVecDeque<VmEntry>,
    create_bubble_dialog: Controller<CreateBubbleDialog>,
    warn_close_dialog: Controller<WarnCloseDialog>,
    settings_dialog: Controller<BubbleSettingsDialog>,
    apps_dialog: Controller<AppsDialog>,
    currently_creating_bubble: bool,
    image_status: ImageStatus,
    root: relm4::adw::Window,
}

const FORCE_STOP_DELAY_START_SECS: u32 = 60;
const FORCE_STOP_DELAY_SHUTDOWN_SECS: u32 = 20;

#[derive(Debug, Clone)]
enum VMStatus {
    NotRunning,
    /// Ready; holds the connection to its agent.
    Running(Agent),
    InFlux { force_stop_offered: bool },
}

impl VMStatus {
    fn agent(&self) -> Option<&Agent> {
        match self {
            VMStatus::Running(agent) => Some(agent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct VM {
    name: String,
    status: VMStatus,
}

fn load_vms() -> Vec<VM> {
    let vms_dir = get_data_dir().join("vms");
    fs::create_dir_all(&vms_dir).expect("directory to exist or be created");
    fs::read_dir(vms_dir)
        .expect("to exist")
        .map(|dir| VM {
            name: dir
                .expect("to exist")
                .file_name()
                .into_string()
                .expect("path to be serializable"),
            status: VMStatus::NotRunning,
        })
        .collect()
}

#[derive(Debug)]
enum VmMsg {
    PowerToggle(DynamicIndex),
    StartTerminal(DynamicIndex),
    OpenSettings(DynamicIndex),
    OpenApplications,
    OfferForceStop,
}

#[derive(Debug)]
enum VmStateUpdate {
    Update(DynamicIndex, VMStatus),
    OpenSettings(String),
    OpenApplications(String),
}

#[derive(Debug)]
struct VmEntry {
    value: VM,
    spawned: Option<SpawnedVm>,
    force_stop_timer: Option<gtk::glib::JoinHandle<()>>,
}

impl VmEntry {
    fn offer_force_stop_after(&mut self, secs: u32, sender: &AsyncFactorySender<Self>) {
        if let Some(timer) = self.force_stop_timer.take() {
            timer.abort();
        }
        let sender = sender.clone();
        self.force_stop_timer = Some(relm4::spawn_local(async move {
            gtk::glib::timeout_future_seconds(secs).await;
            sender.input(VmMsg::OfferForceStop);
        }));
    }

    fn confirm_force_stop(&self) {
        let Some(spawned) = self.spawned.clone() else { return };
        let dialog = relm4::adw::AlertDialog::new(
            Some(&format!("Force Stop “{}”?", self.value.name)),
            Some(
                "Only do this if you're sure that the instance will not recover on its own \
                or you are alright with force-stopping processes which potentially have work left to do. \
                If you're wondering what happened, check out application logs via eg. journalctl"
            ),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("force-stop", "Force Stop")]);
        dialog.set_response_appearance("force-stop", relm4::adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.connect_response(Some("force-stop"), move |_, _| spawned.force_stop());
        dialog.present(relm4::main_application().active_window().as_ref());
    }
}

#[relm4::factory(async)]
impl AsyncFactoryComponent for VmEntry {
    type Init = VM;
    type Input = VmMsg;
    type Output = VmStateUpdate;
    type CommandOutput = ();
    type ParentWidget = gtk::ListBox;

    view! {
        #[root]
        relm4::adw::ActionRow {
            set_title: &self.value.name,
            add_prefix = &gtk::Image {
                set_icon_name: Some("computer-symbolic")
            },
            add_suffix = &relm4::adw::Spinner {
                #[watch]
                set_visible: matches!(self.value.status, VMStatus::InFlux { .. }),
            },
            add_suffix = &gtk::Box {
                set_orientation: gtk::Orientation::Horizontal,
                set_css_classes: &["linked"],
                append = &gtk::Button {
                    #[watch]
                    set_sensitive: matches!(self.value.status, VMStatus::NotRunning),
                    set_icon_name: "applications-system-symbolic",
                    set_tooltip_text: Some("Settings"),
                    connect_clicked[sender, index] => move |_| {
                        sender.input(VmMsg::OpenSettings(index.clone()));
                    }
                },
                append = &gtk::Button {
                    #[watch]
                    set_sensitive: !matches!(self.value.status, VMStatus::InFlux { force_stop_offered: false }),
                    #[watch]
                    set_icon_name: match self.value.status {
                        VMStatus::NotRunning => "media-playback-start-symbolic",
                        VMStatus::InFlux { force_stop_offered: true } => "process-stop-symbolic",
                        VMStatus::Running(_) | VMStatus::InFlux { .. } => "media-playback-stop-symbolic",
                    },
                    #[watch]
                    set_css_classes: match self.value.status {
                        VMStatus::Running(_) | VMStatus::InFlux { force_stop_offered: true } => &["destructive-action"],
                        VMStatus::NotRunning | VMStatus::InFlux { force_stop_offered: false } => &[],
                    },
                    #[watch]
                    set_tooltip_text: Some(match self.value.status {
                        VMStatus::NotRunning => "Start",
                        VMStatus::Running(_) => "Shut Down",
                        VMStatus::InFlux { force_stop_offered: false } => "Starting or shutting down",
                        VMStatus::InFlux { force_stop_offered: true } => "Force Stop",
                    }),
                    connect_clicked[sender, index] => move |_| {
                        sender.input(VmMsg::PowerToggle(index.clone()));
                    }
                },
                append = &gtk::Button {
                    #[watch]
                    set_sensitive: matches!(self.value.status, VMStatus::Running(_)),
                    set_icon_name: "utilities-terminal-symbolic",
                    set_tooltip_text: Some("Start terminal emulator instance"),
                    connect_clicked[sender, index] => move |_| {
                        sender.input(VmMsg::StartTerminal(index.clone()));
                    }
                },
                append = &gtk::Button {
                    #[watch]
                    set_sensitive: matches!(self.value.status, VMStatus::Running(_)),
                    set_icon_name: "view-grid-symbolic",
                    set_tooltip_text: Some("Applications"),
                    connect_clicked[sender] => move |_| {
                        sender.input(VmMsg::OpenApplications);
                    }
                },
            }
        }
    }

    async fn init_model(
        value: Self::Init,
        _index: &DynamicIndex,
        _sender: AsyncFactorySender<Self>,
    ) -> Self {
        Self { value, spawned: None, force_stop_timer: None }
    }
    async fn update(&mut self, msg: Self::Input, sender: AsyncFactorySender<Self>) {
        let vm_name: String = self.value.name.clone();
        match msg {
            VmMsg::OpenSettings(_index) => {
                sender.output(VmStateUpdate::OpenSettings(vm_name)).unwrap();
            },
            VmMsg::OpenApplications => {
                sender.output(VmStateUpdate::OpenApplications(vm_name)).unwrap();
            },
            VmMsg::PowerToggle(index) => {
                match &self.value.status {
                    VMStatus::Running(agent) => {
                        let agent = agent.clone();
                        sender.output(VmStateUpdate::Update(index, VMStatus::InFlux { force_stop_offered: false })).unwrap();
                        self.offer_force_stop_after(FORCE_STOP_DELAY_SHUTDOWN_SECS, &sender);
                        relm4::spawn_local(async move {
                            match agent_request(&agent, hyper::Method::POST, "/shutdown", None).await {
                                Ok((status, _)) if status.is_success() => {},
                                Ok((status, body)) => eprintln!("bubble {vm_name}: shutdown request failed: {status}: {body}"),
                                Err(error) => eprintln!("bubble {vm_name}: shutdown request failed: {error}"),
                            }
                        });
                    },
                    VMStatus::InFlux { force_stop_offered: true } => {
                        self.confirm_force_stop();
                    },
                    VMStatus::InFlux { force_stop_offered: false } => {},
                    VMStatus::NotRunning => {
                        let (spawned, agent_port) = spawn_vm(&vm_name);
                        self.spawned = Some(spawned.clone());
                        sender.output(VmStateUpdate::Update(index.clone(), VMStatus::InFlux { force_stop_offered: false })).unwrap();
                        self.offer_force_stop_after(FORCE_STOP_DELAY_START_SECS, &sender);
                        relm4::spawn_local(async move {
                            let connecting = relm4::spawn_local({
                                let (sender, index) = (sender.clone(), index.clone());
                                async move {
                                    match Agent::connect(agent_port.into()).await {
                                        Ok(agent) => {
                                            sender.output(VmStateUpdate::Update(index, VMStatus::Running(agent.clone()))).unwrap();
                                            Some(agent)
                                        }
                                        Err(error) => {
                                            eprintln!("bubble {vm_name}: {error}");
                                            None
                                        }
                                    }
                                }
                            });
                            spawned.crosvm_process.wait_future().await.expect("vm to stop");
                            spawned.passt_process.wait_future().await.expect("passt to stop");
                            spawned.gpu_process.wait_future().await.expect("gpu device to stop");
                            spawned.console_process.wait_future().await.expect("console device to stop");
                            let _agent = connecting.await;
                            sender.output(VmStateUpdate::Update(index, VMStatus::NotRunning)).unwrap();
                        });
                    },
                }
            },
            VmMsg::OfferForceStop => {
                if let VMStatus::InFlux { force_stop_offered } = &mut self.value.status {
                    *force_stop_offered = true;
                }
            },
            VmMsg::StartTerminal(_index) => {
                let Some(agent) = self.value.status.agent().cloned() else { return };
                relm4::spawn_local(async move {
                    let _ = agent_request(&agent, hyper::Method::POST, "/spawn-terminal", None).await;
                });
            }
        }
    }
}

#[derive(Debug)]
enum AppMsg {
    RequestImageDownload,
    DownloadImage,
    FinishImageDownload,
    ShowBubbleCreationDialog,
    HideBubbleCreationDialog,
    CreateNewBubble(String),
    HandleVMStatusUpdate(DynamicIndex, VMStatus),
    FinishBubbleCreation,
    CloseApplication,
    OpenBubbleSettings(String),
    OpenBubbleApplications(String),
    DeleteBubble(String),
    StartApplication(launcher::StartRequest),
}

#[relm4::component]
impl SimpleComponent for App {
    type Init = ();
    type Input = AppMsg;
    type Output = ();

    view! {
        #[root]
        relm4::adw::Window {
            set_title: Some("Bubbles"),
            set_default_size: (600, 600),

            relm4::adw::ToolbarView {
                add_top_bar = &relm4::adw::HeaderBar {
                    #[wrap(Some)]
                    set_title_widget = &relm4::adw::ViewSwitcher {
                        set_stack: Some(&stack),
                        set_policy: relm4::adw::ViewSwitcherPolicy::Wide
                    },
                    pack_end = &gtk::Button{
                        set_icon_name: "list-add-symbolic",
                        #[watch]
                        set_sensitive: !model.currently_creating_bubble && model.image_status == ImageStatus::Present,
                        set_tooltip_text: Some("Create new bubble"),
                        connect_clicked => AppMsg::ShowBubbleCreationDialog,
                    },
                    pack_end = &relm4::adw::Spinner{
                        #[watch]
                        set_visible: model.currently_creating_bubble
                    },
                },
                #[wrap(Some)]
                set_content: stack = &relm4::adw::ViewStack {
                    add = &gtk::ListBox {
                        append = &relm4::adw::ActionRow {
                            set_title: "Debian 13 Bubbles Distribution",
                            add_prefix = &gtk::Image {
                                set_icon_name: Some("drive-harddisk-system-symbolic")
                            },
                            add_suffix = &gtk::Box {
                                set_orientation: gtk::Orientation::Horizontal,
                                set_spacing: 5,
                                append = &gtk::Label {
                                    #[watch]
                                    set_label: match model.image_status {
                                        ImageStatus::Present => "Ready",
                                        ImageStatus::NotPresent => "Not downloaded",
                                        ImageStatus::Downloading => "Downloading...",
                                    }
                                },
                                append = &gtk::Button {
                                    #[watch]
                                    set_sensitive: model.image_status != ImageStatus::Downloading,
                                    #[watch]
                                    set_icon_name: match model.image_status {
                                        ImageStatus::Present => "view-refresh-symbolic",
                                        ImageStatus::NotPresent => "folder-download-symbolic",
                                        ImageStatus::Downloading => "image-loading-symbolic",
                                    },
                                    connect_clicked => AppMsg::RequestImageDownload,
                                }
                            }
                        }
                    } -> {
                        set_name: Some("images"),
                        set_title: Some("Images"),
                        set_icon_name: Some("drive-harddisk-system-symbolic")
                    },
                    #[local_ref]
                    add = vms_stack -> gtk::Stack {
                        add_named[Some("create-view")] = &relm4::adw::StatusPage {
                            set_title: "No bubbles here, yet",
                            set_description: Some("Make sure to download an image, then click below."),
                            set_icon_name: Some("computer"),
                            #[wrap(Some)]
                            set_child = &gtk::Button {
                                #[watch]
                                set_sensitive: !model.currently_creating_bubble && model.image_status == ImageStatus::Present,
                                set_css_classes: &["pill", "suggested-action"],
                                set_label: "Create new Bubble",
                                connect_clicked => AppMsg::ShowBubbleCreationDialog
                            }
                        },
                        #[watch]
                        set_visible_child_name: match model.vms.len() {
                            0 => "create-view",
                            _ => "vm-view",
                        },
                    } -> {
                        set_name: Some("bubbles"),
                        set_title: Some("Bubbles"),
                        set_icon_name: Some("computer-symbolic"),
                    },
                    set_visible_child_name: "bubbles",
                }
            },

            connect_close_request[sender] => move |_| {
                sender.input(AppMsg::CloseApplication);
                gtk::glib::signal::Propagation::Stop
            }
        },
    }

    fn init(
        _none: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let vms: AsyncFactoryVecDeque<VmEntry> =
            AsyncFactoryVecDeque::builder()
                .launch_default()
                .forward(sender.input_sender(), |output| match output {
                    VmStateUpdate::Update(index, status_update) => AppMsg::HandleVMStatusUpdate(index, status_update),
                    VmStateUpdate::OpenSettings(name) => AppMsg::OpenBubbleSettings(name),
                    VmStateUpdate::OpenApplications(name) => AppMsg::OpenBubbleApplications(name),
                });
        let create_bubble_dialog = CreateBubbleDialog::builder()
            .launch(())
            .forward(sender.input_sender(), std::convert::identity);
        let warn_close_dialog = WarnCloseDialog::builder()
            .launch(())
            .forward(sender.input_sender(), std::convert::identity);
        let settings_dialog = BubbleSettingsDialog::builder()
            .launch(())
            .forward(sender.input_sender(), |output| match output {
                BubbleSettingsOutput::DeleteBubble(name) => AppMsg::DeleteBubble(name),
            });
        let apps_dialog = AppsDialog::builder().launch(()).detach();

        let mut model = App {
            vms,
            create_bubble_dialog,
            warn_close_dialog,
            settings_dialog,
            apps_dialog,
            root: root.clone(),
            currently_creating_bubble: false,
            image_status: determine_download_status(),
        };
        for vm in load_vms() {
            model.vms.guard().push_back(vm);
        }
        let vms_stack = &gtk::Stack::new();
        vms_stack.add_named(model.vms.widget(), Some("vm-view"));

        let widgets = view_output!();

        ComponentParts { model, widgets }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>) {
        match msg {
            AppMsg::ShowBubbleCreationDialog=>{
                self.create_bubble_dialog.widgets().dialog.present(Some(&self.root));
            }
            AppMsg::HideBubbleCreationDialog=>{
                self.create_bubble_dialog.widgets().dialog.close();
            }
            AppMsg::CreateNewBubble(name) => {
                let existing_names: Vec<String> = self.vms.guard()
                    .iter()
                    .filter_map(|entry| entry.map(|e| e.value.name.clone()))
                    .collect();

                if existing_names.contains(&name) {
                    println!("vm already exists. Skipping");
                    return;
                }
                self.currently_creating_bubble = true;
                spawn(async move {
                    create_vm(name).await;
                    sender.input(AppMsg::FinishBubbleCreation);
                });
            }
            AppMsg::FinishBubbleCreation=>{
                self.currently_creating_bubble = false;
                let mut guard = self.vms.guard();
                let existing_names: Vec<String> = guard
                    .iter()
                    .filter_map(|entry| entry.map(|e| e.value.name.clone()))
                    .collect();
                for vm in load_vms() {
                    if !existing_names.contains(&vm.name) {
                        guard.push_back(vm);
                    }
                }
            }
            AppMsg::RequestImageDownload => {
                if self.image_status != ImageStatus::Present {
                    sender.input(AppMsg::DownloadImage);
                    return;
                }
                let dialog = relm4::adw::AlertDialog::new(
                    Some("Re-download image?"),
                    Some(
                        "Does not affect existing bubbles; Mind that the installed image will be removed."
                    ),
                );
                dialog.add_responses(&[("cancel", "Cancel"), ("download", "Download")]);
                dialog.set_response_appearance("download", relm4::adw::ResponseAppearance::Destructive);
                dialog.set_default_response(Some("cancel"));
                dialog.set_close_response("cancel");
                dialog.connect_response(Some("download"), move |_, _| {
                    sender.input(AppMsg::DownloadImage);
                });
                dialog.present(Some(&self.root));
            }
            AppMsg::DownloadImage => {
                if self.image_status == ImageStatus::Downloading {
                    return;
                }
                self.image_status = ImageStatus::Downloading;
                relm4::spawn_local(async move {
                    download_image().await;
                    sender.input(AppMsg::FinishImageDownload);
                });
            }
            AppMsg::FinishImageDownload => {
                self.image_status = determine_download_status();
            }
            AppMsg::HandleVMStatusUpdate(index, status_update) => {
                let agent = status_update.agent().cloned();
                let mut guard = self.vms.guard();
                let vm = &mut guard.get_mut(index.current_index()).unwrap().value;
                vm.status = status_update;
                self.apps_dialog.emit(AppsMsg::AgentChanged(vm.name.clone(), agent));
            }
            AppMsg::OpenBubbleSettings(name) => {
                self.settings_dialog.sender().send(BubbleSettingsMsg::Load(name)).unwrap();
                self.settings_dialog.widgets().dialog.present(Some(&self.root));
            }
            AppMsg::OpenBubbleApplications(name) => {
                let agent = self.agent_of(&name);
                self.apps_dialog.emit(AppsMsg::Load(name, agent));
                self.apps_dialog.widgets().dialog.present(Some(&self.root));
            }
            AppMsg::DeleteBubble(name) => {
                relm4::spawn_local(apps::uninstall_launchers(exports::load(&name)));
                let _ = fs::remove_dir_all(vm_dir(&name));
                let position = self.vms.iter()
                    .position(|entry| entry.is_some_and(|entry| entry.value.name == name));
                if let Some(index) = position {
                    self.vms.guard().remove(index);
                }
            }
            AppMsg::CloseApplication => {
                let vm_running = self.vms.iter()
                    .flatten()
                    .any(|entry| !matches!(entry.value.status, VMStatus::NotRunning));
                if self.image_status == ImageStatus::Downloading || self.currently_creating_bubble || vm_running {
                    self.warn_close_dialog.widgets().dialog.present(Some(&self.root));
                    return
                }

                relm4::main_application().quit();
            }
            AppMsg::StartApplication(request) => {
                let agent = self.agent_of(&request.bubble);
                launcher::answer(request, agent);
            }
        }
    }
}

impl App {
    fn agent_of(&self, bubble: &str) -> Option<Agent> {
        self.vms
            .iter()
            .flatten()
            .find(|entry| entry.value.name == bubble)
            .and_then(|entry| entry.value.status.agent().cloned())
    }
}

static APP_BROKER: MessageBroker<AppMsg> = MessageBroker::new();

fn main() {
    let app = RelmApp::new(APP_ID).with_broker(&APP_BROKER);
    launcher::setup(&relm4::main_application(), |request| {
        APP_BROKER.send(AppMsg::StartApplication(request));
    });
    app.run::<App>(());
}
