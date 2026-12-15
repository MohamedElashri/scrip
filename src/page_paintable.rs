use gdk::{prelude::*, subclass::prelude::*};
use gtk::{gdk, glib};

mod imp {
    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    pub struct Page {
        pub texture: RefCell<Option<gdk::Texture>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Page {
        const NAME: &'static str = "ScripPagePaintable";
        type Type = super::Page;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Page {}

    impl PaintableImpl for Page {
        fn flags(&self) -> gdk::PaintableFlags {
            gdk::PaintableFlags::SIZE
        }

        fn current_image(&self) -> gdk::Paintable {
            self.texture
                .borrow()
                .as_ref()
                .expect("initialized page")
                .clone()
                .upcast()
        }

        fn intrinsic_width(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .expect("initialized page")
                .width()
        }

        fn intrinsic_height(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .expect("initialized page")
                .height()
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            self.current_image().snapshot(snapshot, width, height);
        }
    }
}

glib::wrapper! {
    pub struct Page(ObjectSubclass<imp::Page>) @implements gdk::Paintable;
}

impl Page {
    pub fn new(texture: &gdk::Texture) -> Self {
        let page: Self = glib::Object::new();
        page.imp().texture.replace(Some(texture.clone()));
        page
    }

    pub fn update(&self, texture: &gdk::Texture) -> bool {
        if self.intrinsic_width() != texture.width() || self.intrinsic_height() != texture.height()
        {
            return false;
        }
        self.imp().texture.replace(Some(texture.clone()));
        self.invalidate_contents();
        true
    }
}
