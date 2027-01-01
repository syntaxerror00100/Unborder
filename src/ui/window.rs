//! A native window that shows an egui interface.

use super::raster::{Painter, Target};
use anyhow::{Result, anyhow};
use egui::{Context, Ui, ViewportBuilder, ViewportCommand, ViewportId, ViewportInfo, WindowLevel};
use softbuffer::Surface;
use std::{
    num::NonZeroU32,
    rc::Rc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    event::{StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy, OwnedDisplayHandle},
    window::{Window, WindowId},
};

/// The shortest time between two frames. A gaming mouse reports a thousand moves a second,
/// and drawing each of them would keep the processor busy for nothing.
const FRAME: Duration = Duration::from_millis(16);

enum Wake {
    Repaint(Duration),
    Accessibility(egui_winit::accesskit_winit::Event),
}

impl From<egui_winit::accesskit_winit::Event> for Wake {
    fn from(event: egui_winit::accesskit_winit::Event) -> Self {
        Self::Accessibility(event)
    }
}

/// Shows the window until it is closed. `draw` describes its contents, every time something
/// has changed.
pub fn run(ctx: Context, builder: ViewportBuilder, draw: impl FnMut(&mut Ui)) -> Result<()> {
    let event_loop = EventLoop::<Wake>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let wake = proxy.clone();
    ctx.set_request_repaint_callback(move |request| {
        let _ = wake.send_event(Wake::Repaint(request.delay));
    });
    let mut host = Host {
        ctx,
        builder,
        draw,
        proxy,
        shown: None,
        painted: None,
        repaint_at: None,
        error: None,
    };
    event_loop.run_app(&mut host)?;
    host.error.map_or(Ok(()), Err)
}

struct Host<F> {
    ctx: Context,
    builder: ViewportBuilder,
    draw: F,
    proxy: EventLoopProxy<Wake>,
    shown: Option<Shown>,
    painted: Option<Instant>,
    repaint_at: Option<Instant>,
    error: Option<anyhow::Error>,
}

struct Shown {
    window: Rc<Window>,
    surface: Surface<OwnedDisplayHandle, Rc<Window>>,
    input: egui_winit::State,
    info: ViewportInfo,
    painter: Painter,
}

impl<F: FnMut(&mut Ui)> Host<F> {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<Shown> {
        // Hidden until it has been drawn once, so it never flashes white.
        let builder = self.builder.clone().with_visible(false);
        let attributes = egui_winit::create_winit_window_attributes(&self.ctx, builder)
            .with_window_icon(crate::platform::window_icon());
        let window = Rc::new(event_loop.create_window(attributes)?);
        if let Some(monitor) = window.current_monitor() {
            let (screen, size) = (monitor.size(), window.outer_size());
            let offset = |screen: u32, size: u32| screen.saturating_sub(size) as i32 / 2;
            window.set_outer_position(winit::dpi::PhysicalPosition::new(
                monitor.position().x + offset(screen.width, size.width),
                monitor.position().y + offset(screen.height, size.height),
            ));
        }
        let context = softbuffer::Context::new(event_loop.owned_display_handle())
            .map_err(|e| anyhow!("{e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        let mut input = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            window.theme(),
            None,
        );
        input.init_accesskit(event_loop, &window, self.proxy.clone());
        Ok(Shown {
            window,
            surface,
            input,
            info: Default::default(),
            painter: Default::default(),
        })
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let Some(shown) = &mut self.shown else {
            return Ok(());
        };
        self.repaint_at = None;
        self.painted = Some(Instant::now());

        egui_winit::update_viewport_info(&mut shown.info, &self.ctx, &shown.window, false);
        let mut input = shown.input.take_egui_input(&shown.window);
        input.viewports.insert(ViewportId::ROOT, shown.info.clone());
        let output = self.ctx.run_ui(input, &mut self.draw);
        shown
            .input
            .handle_platform_output(&shown.window, output.platform_output);

        let size = shown.window.inner_size();
        let sizes = (NonZeroU32::new(size.width), NonZeroU32::new(size.height));
        let scale = output.pixels_per_point;
        let primitives = self.ctx.tessellate(output.shapes, scale);
        // While minimised there is nothing to draw on, but textures must still be kept.
        let mut spare = vec![];
        let mut target = Target {
            pixels: &mut spare,
            width: 0,
            height: 0,
        };
        if let (Some(width), Some(height)) = sizes {
            shown
                .surface
                .resize(width, height)
                .map_err(|e| anyhow!("{e}"))?;
            let mut buffer = shown.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
            target.pixels = &mut buffer;
            (target.width, target.height) = (size.width as usize, size.height as usize);
            shown
                .painter
                .paint(&mut target, scale, &primitives, output.textures_delta);
            buffer.present().map_err(|e| anyhow!("{e}"))?;
            shown.window.set_visible(true);
        } else {
            shown
                .painter
                .paint(&mut target, scale, &[], output.textures_delta);
        }

        let mut next = Duration::MAX;
        for (_, mut viewport) in output.viewport_output {
            if viewport.commands.contains(&ViewportCommand::Close) {
                event_loop.exit();
            }
            // `winit` does not say that the keyboard should stay where it is.
            viewport.commands.retain(|command| match command {
                ViewportCommand::WindowLevel(level) => {
                    let is_on_top = *level == WindowLevel::AlwaysOnTop;
                    crate::platform::keep_on_top(&shown.window, is_on_top);
                    false
                }
                ViewportCommand::RequestUserAttention(_) => {
                    crate::platform::show_without_focus(&shown.window);
                    true
                }
                _ => true,
            });
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut shown.info,
                viewport.commands,
                &shown.window,
                &mut vec![],
            );
            next = next.min(viewport.repaint_delay);
        }
        self.schedule(next);
        Ok(())
    }

    fn schedule(&mut self, delay: Duration) {
        if let Some(at) = Instant::now().checked_add(delay) {
            let at = self.painted.map_or(at, |last| at.max(last + FRAME));
            self.repaint_at = Some(self.repaint_at.map_or(at, |old| old.min(at)));
        }
    }

    fn stop_on_error(&mut self, event_loop: &ActiveEventLoop, result: Result<()>) {
        if let Err(e) = result {
            self.error = Some(e);
            event_loop.exit();
        }
    }
}

impl<F: FnMut(&mut Ui)> ApplicationHandler<Wake> for Host<F> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shown.is_none() {
            let opened = self.open(event_loop).map(|shown| self.shown = Some(shown));
            let result = opened.and_then(|_| self.paint(event_loop));
            self.stop_on_error(event_loop, result);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(shown) = &mut self.shown else { return };
        let response = shown.input.on_window_event(&shown.window, &event);
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            // Drawing right away keeps the contents attached to the edge being dragged.
            WindowEvent::RedrawRequested | WindowEvent::Resized(_) => {
                let result = self.paint(event_loop);
                self.stop_on_error(event_loop, result);
            }
            _ if response.repaint => self.schedule(Duration::ZERO),
            _ => {}
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, wake: Wake) {
        match wake {
            Wake::Repaint(delay) => self.schedule(delay),
            Wake::Accessibility(event) => {
                use egui_winit::accesskit_winit::WindowEvent::*;
                match event.window_event {
                    InitialTreeRequested => self.ctx.enable_accesskit(),
                    ActionRequested(request) => {
                        if let Some(shown) = &mut self.shown {
                            shown.input.on_accesskit_action_request(request);
                        }
                    }
                    AccessibilityDeactivated => self.ctx.disable_accesskit(),
                }
                self.schedule(Duration::ZERO);
            }
        }
    }

    fn new_events(&mut self, _: &ActiveEventLoop, _: StartCause) {
        if self.repaint_at.is_some_and(|at| at <= Instant::now()) {
            self.repaint_at = None;
            if let Some(shown) = &self.shown {
                shown.window.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(match self.repaint_at {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }
}
