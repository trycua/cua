// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed entry points for libraries whose availability is checked at runtime.

/// A table of a library's functions. `$sys` names a binding to type-check them
/// against; without one, the signatures given here are the only declaration.
macro_rules! entry_points {
    ($table:ident, $sys:ident, { $($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)* }) => {
        // Type-check against the binding without linking the symbols.
        $(const _: unsafe extern "C" fn($($arg),*) $(-> $ret)? = $sys::$name;)*
        $crate::wayland::dynamic_library::entry_points! { $table, {
            $($name: fn($($arg),*) $(-> $ret)?;)*
        }}
    };
    ($table:ident, { $($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)* }) => {
        pub(crate) struct $table {
            $(pub(crate) $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            _library: libloading::Library,
        }

        impl $table {
            /// # Safety
            /// The caller must satisfy the library's load-time initialisers.
            unsafe fn open(soname: &str) -> Result<Self, libloading::Error> {
                // SAFETY: the caller establishes the library's load-time requirements.
                let library = unsafe { libloading::Library::new(soname) }?;
                $(
                    // SAFETY: the symbol has the type declared for it; the table
                    // owns the library for as long as its pointers are used.
                    let $name = *unsafe {
                        library.get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                            concat!(stringify!($name), "\0").as_bytes(),
                        )
                    }?;
                )*
                Ok(Self { $($name,)* _library: library })
            }
        }
    };
}

pub(crate) use entry_points;
