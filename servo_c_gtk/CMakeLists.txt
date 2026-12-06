cmake_minimum_required(VERSION 3.20)

project(servo_c_gtk C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)

find_package(PkgConfig REQUIRED)

# Resolve standard install dirs (CMAKE_INSTALL_LIBDIR -> lib64 on Fedora,
# CMAKE_INSTALL_BINDIR -> bin). Configure with -DCMAKE_INSTALL_PREFIX=/usr to
# land the libraries in /usr/lib64.
include(GNUInstallDirs)

# GObject-introspection (GIR) is not available/meaningful when cross-compiling
# for Windows with MinGW: g-ir-scanner builds and RUNS a helper against the
# target library, which can't be executed from the cross toolchain. Default the
# GIR build off for MinGW; it stays on for native builds. Can be overridden with
# -DBUILD_GIR=ON/OFF.
if(LINUX)
    option(BUILD_GIR "Build GObject-introspection GIR/typelib" ON)
else()
    option(BUILD_GIR "Build GObject-introspection GIR/typelib" OFF)
endif()

# Both the GTK3 and GTK4 variants of the library are built together, each
# against its own GTK. The two libraries share the same public API and the same
# Rust runtime (libservoshell); only the GTK internals differ.
pkg_check_modules(GTK3 REQUIRED gtk+-3.0)
pkg_check_modules(GTK4 REQUIRED gtk4)

# gtk-unix-print is what lets servo_gtk_web_view_print_pdf() hand a PDF straight
# to a CUPS queue (GtkPrintJob + gtk_print_job_set_source_file), with no
# rasterisation and no Poppler. It ships with GTK on Unix but does not exist for
# MinGW/Windows, which uses the shell print verb instead. Both are optional:
# without either, servo_gtk_web_view_can_print() reports FALSE.
pkg_check_modules(GTK3_UNIX_PRINT QUIET gtk+-unix-print-3.0)
pkg_check_modules(GTK4_UNIX_PRINT QUIET gtk4-unix-print)
# The microphone pages get (servo-gtk-microphone.c) is captured with
# GStreamer. Optional: without it the libraries build as before and pages get
# no microphone.
pkg_check_modules(GSTREAMER QUIET gstreamer-1.0 gstreamer-app-1.0)
if(GSTREAMER_FOUND)
    message(STATUS "GStreamer ${GSTREAMER_gstreamer-1.0_VERSION}: pages get the system microphone")
else()
    message(STATUS "GStreamer not found: pages get no microphone")
endif()
if(BUILD_GIR)
    pkg_check_modules(GOBJECT_INTROSPECTION REQUIRED gobject-introspection-1.0)
endif()

# Library version (full VERSION x.y.z) and ABI major (SOVERSION). These drive
# each servogtkN's VERSION/SOVERSION and the libservoshell.so symlink chain below.
set(SERVO_VERSION 0.8.0)
set(SERVO_SOVERSION 0)

# GObject-introspection namespace is shared; only the nsversion differs per GTK
# major (ServoGtk-3.0 / ServoGtk-4.0).
set(SERVO_GTK_NAMESPACE ServoGtk)

# The "look next to me" RPATH token, so an installed binary finds its siblings
# in the same directory. ELF spells it $ORIGIN, Mach-O spells it @loader_path.
if(APPLE)
    set(SERVO_ORIGIN "@loader_path")
else()
    set(SERVO_ORIGIN "$ORIGIN")
endif()

# ==========================================================================
# Rust Servo wrapper (libservoshell), built once and shared by both libraries.
# ==========================================================================
# The Servo wrapper is built by Cargo (crate-type = cdylib). Rather than rely on
# a pre-built artifact, drive Cargo from CMake so the .so is always built (and
# rebuilt on source changes) before the C libraries link against it.
#find_program(CARGO_EXECUTABLE cargo
find_program(RUSTUP_EXECUTABLE rustup
        HINTS $ENV{CARGO_HOME}/bin $ENV{HOME}/.cargo/bin
        REQUIRED
)

# Cargo only emits into target/debug or target/release. Map the CMake build type
# onto those two: anything that isn't a Debug build links the optimized profile.
if(NOT CMAKE_BUILD_TYPE OR CMAKE_BUILD_TYPE STREQUAL "Debug")
    set(CARGO_BUILD_FLAGS "")
    set(CARGO_PROFILE_DIR "debug")
else()
    set(CARGO_BUILD_FLAGS "--release")
    set(CARGO_PROFILE_DIR "release")
endif()

# When cross-compiling for Windows with MinGW, drive Cargo at the matching
# Windows Rust target so the crate is built for the same ABI as the C library.
# Cargo then emits into target/<triple>/<profile> instead of target/<profile>.
# Fedora's MSVC-ABI cross environment uses x86_64-pc-windows-msvc; override
# CARGO_TARGET_TRIPLE for a different target/ABI. Read the note on the GNU ABI
# in the WIN32 block below before reaching for a *-windows-gnu triple.
if(MINGW)
    set(CARGO_TARGET_TRIPLE "x86_64-pc-windows-msvc"
            CACHE STRING "Rust target triple for the Cargo cdylib build")
    set(CARGO_TARGET_FLAGS --target ${CARGO_TARGET_TRIPLE})
    set(SERVO_OUTPUT_DIR ${CMAKE_CURRENT_SOURCE_DIR}/target/${CARGO_TARGET_TRIPLE}/${CARGO_PROFILE_DIR})
else()
    set(CARGO_TARGET_FLAGS "")
    set(SERVO_OUTPUT_DIR ${CMAKE_CURRENT_SOURCE_DIR}/target/${CARGO_PROFILE_DIR})
endif()

# Re-run Cargo when any Rust source or the manifest changes. Cargo's own
# incremental build makes a no-op invocation cheap.
#
# third_party/ holds the crates patched in via [patch.crates-io] in Cargo.toml.
# They must be listed too: editing one changes the cdylib, but Cargo is invoked
# through a custom command, so without a declared dependency Ninja reports
# "no work to do" and silently keeps the stale library.
# servo/*.js are compiled in with include_str! (the AudioWorklet shim), so they
# are sources of the cdylib as much as the .rs files.
file(GLOB_RECURSE SERVO_SOURCES CONFIGURE_DEPENDS
        ${CMAKE_CURRENT_SOURCE_DIR}/servo/*.rs
        ${CMAKE_CURRENT_SOURCE_DIR}/servo/*.js
        ${CMAKE_CURRENT_SOURCE_DIR}/third_party/*.rs
)

set(CARGO_DEPENDS
        ${SERVO_SOURCES}
        ${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml
        ${CMAKE_CURRENT_SOURCE_DIR}/Cargo.lock
        ${CMAKE_CURRENT_SOURCE_DIR}/build.rs
        ${CMAKE_CURRENT_SOURCE_DIR}/.cargo/config.toml
)

if(WIN32)
    # PE/DLL: no soname or versioned symlink chain. Cargo emits the cdylib named
    # after the crate (libservoshell.dll) plus an import library. The libraries
    # link against the import library; the DLL is loaded by file name from the
    # executable's directory at run time. The MSVC ABI names the import library
    # libservoshell.dll.lib; the GNU ABI uses libservoshell.dll.a.
    set(CARGO_OUTPUT ${SERVO_OUTPUT_DIR}/libservoshell.dll)

    # The cdylib build proper. The MSVC branch wraps this in a shell that sets
    # up the cross environment first; the GNU branch runs it as it stands.
    string(JOIN " " CARGO_CMDLINE "\"${RUSTUP_EXECUTABLE}\"" run nightly
            cargo build ${CARGO_BUILD_FLAGS} ${CARGO_TARGET_FLAGS})
    set(CARGO_BUILD_COMMAND ${RUSTUP_EXECUTABLE} run nightly cargo build
            ${CARGO_BUILD_FLAGS} ${CARGO_TARGET_FLAGS})

    if(CARGO_TARGET_TRIPLE MATCHES "msvc")
        set(SERVO_IMPLIB ${SERVO_OUTPUT_DIR}/libservoshell.dll.lib)

        # The MSVC ABI needs cargo-xwin's headers, import libraries and
        # lld-link -- but it cannot come through `cargo xwin build`, which
        # breaks this crate. See the Makefile's `toolchain` target for how the
        # SDK is provisioned.
        #
        # `cargo xwin build` exports its flags twice: target-scoped in
        # CARGO_TARGET_<TRIPLE>_RUSTFLAGS, and globally in
        # CARGO_ENCODED_RUSTFLAGS. Cargo hands the global one down to build
        # scripts, and five crates new in mozjs_sys 153 -- mozjs_locale_glue,
        # mozjs_properties_glue, mozjs_normalizer_glue, mozjs_collator_glue and
        # mozjs_unicode_bidi_ffi -- run cbindgen, which shells out to
        # `cargo metadata`. That nested Cargo has no --target, so it applies the
        # MSVC-only flags to the host and rustc refuses them:
        #
        #     error: linker flavor `lld-link` is incompatible with the current target
        #
        # `cargo xwin env` prints the same environment minus the global
        # variable. Dropping the target-scoped rustflags as well leaves
        # .cargo/config.toml the only source of rustflags -- host-safe, and
        # still carrying the -Ztls-model=global-dynamic this project requires.
        # Nothing is lost: lld-link still arrives via
        # CARGO_TARGET_<TRIPLE>_LINKER and the import libraries via LIB, and
        # Cargo leaks neither of those into build scripts.
        #
        # Backticks, not $(...), so Makefile generators cannot eat the
        # substitution -- and `&&` rather than `;` to separate the steps,
        # because a semicolon inside this string would split it into separate
        # arguments when CMake expands the command as a list.
        string(TOUPPER "${CARGO_TARGET_TRIPLE}" XWIN_TRIPLE_ENV)
        string(REPLACE "-" "_" XWIN_TRIPLE_ENV "${XWIN_TRIPLE_ENV}")
        set(XWIN_SCRIPT "eval \"`cargo xwin env --target ${CARGO_TARGET_TRIPLE}`\"")
        string(APPEND XWIN_SCRIPT " && unset RUSTFLAGS CARGO_TARGET_${XWIN_TRIPLE_ENV}_RUSTFLAGS")
        string(APPEND XWIN_SCRIPT " && exec ${CARGO_CMDLINE}")
        set(CARGO_BUILD_COMMAND sh -c "${XWIN_SCRIPT}")
    else()
        set(SERVO_IMPLIB ${SERVO_OUTPUT_DIR}/libservoshell.dll.a)
        # A GNU-ABI triple links through a MinGW gcc rather than cargo-xwin, so
        # plain `cargo build` is what has to run.
        #
        # Nothing reaches this branch today, and the reason is upstream, not
        # here: SpiderMonkey cannot be cross-built for *-windows-gnu.
        # `mozjs_sys`'s makefile.cargo treats every triple containing "windows"
        # as MSVC and appends `--target=x86_64-pc-windows-msvc` to
        # SpiderMonkey's own configure, which then stops at "Cannot find a
        # Visual C++ install for e.g. ATL headers" no matter what CC/CXX point
        # at. Its MinGW branch is gated on MSYSTEM=MINGW64 -- native MSYS2 only,
        # unreachable when cross-compiling. The prebuilt fallback is no way out
        # either: servo/mozjs releases libmozjs-x86_64-pc-windows-msvc.tar.gz
        # and nothing for gnu or gnullvm. Unblocking this means patching the
        # SpiderMonkey build, not this file.
        #
        # The GTK libraries themselves do build with the MinGW UCRT toolchain
        # (`make ucrt` -> ucrt64-cmake -> x86_64-w64-mingw32ucrt-gcc); they link
        # against the MSVC-ABI libservoshell.dll. Mixing the two ABIs is safe
        # here because servo-webview.h pairs every allocation with its own
        # deallocator (servo_webview_free, servo_string_free), so no CRT object
        # ever crosses the DLL boundary.
    endif()

    add_custom_command(
            OUTPUT ${CARGO_OUTPUT} ${SERVO_IMPLIB}
            COMMAND ${CARGO_BUILD_COMMAND}
            WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
            DEPENDS ${CARGO_DEPENDS}
            COMMENT "Building Rust Servo wrapper (${CARGO_CMDLINE})"
            VERBATIM
    )

    add_custom_target(SERVO DEPENDS ${CARGO_OUTPUT} ${SERVO_IMPLIB})
    # What the C libraries link against (import library on Windows).
    set(SERVO_LINK_LIB ${SERVO_IMPLIB})
elseif(APPLE)
    # Mach-O/dylib: same versioned-alias scheme as ELF below, but Apple puts the
    # version *before* the extension (libservoshell.0.5.0.dylib) and calls the
    # embedded library name an install_name instead of a soname. build.rs stamps
    # the crate with install_name @rpath/libservoshell.${SERVO_SOVERSION}.dylib,
    # so dependents record that and resolve it through their own @loader_path
    # RPATH -- the Mach-O analogue of the ELF soname handling below.
    set(CARGO_OUTPUT
            ${SERVO_OUTPUT_DIR}/${CMAKE_SHARED_LIBRARY_PREFIX}libservoshell${CMAKE_SHARED_LIBRARY_SUFFIX}
    )
    # Real, versioned file (dereferenced on install) and the install_name/dev symlinks.
    set(SERVO_REAL   ${SERVO_OUTPUT_DIR}/libservoshell.${SERVO_VERSION}.dylib)
    set(SERVO_SONAME ${SERVO_OUTPUT_DIR}/libservoshell.${SERVO_SOVERSION}.dylib)
    set(SERVO_LINK   ${SERVO_OUTPUT_DIR}/libservoshell.dylib)

    add_custom_command(
            OUTPUT ${CARGO_OUTPUT} ${SERVO_REAL} ${SERVO_SONAME} ${SERVO_LINK}
            COMMAND ${RUSTUP_EXECUTABLE} run nightly cargo build ${CARGO_BUILD_FLAGS}
            COMMAND ${CMAKE_COMMAND} -E create_symlink
                    ${CMAKE_SHARED_LIBRARY_PREFIX}libservoshell${CMAKE_SHARED_LIBRARY_SUFFIX} libservoshell.${SERVO_VERSION}.dylib
            COMMAND ${CMAKE_COMMAND} -E create_symlink libservoshell.${SERVO_VERSION}.dylib libservoshell.${SERVO_SOVERSION}.dylib
            COMMAND ${CMAKE_COMMAND} -E create_symlink libservoshell.${SERVO_SOVERSION}.dylib libservoshell.dylib
            WORKING_DIRECTORY ${SERVO_OUTPUT_DIR}
            DEPENDS ${CARGO_DEPENDS}
            COMMENT "Building Rust Servo wrapper (cargo build ${CARGO_BUILD_FLAGS}) + libservoshell dylib symlinks"
            VERBATIM
    )

    add_custom_target(SERVO DEPENDS ${CARGO_OUTPUT} ${SERVO_LINK})

    # Link against the libservoshell.dylib symlink: the linker reads its
    # install_name (@rpath/libservoshell.0.dylib) and records that as each
    # servogtkN's load command. The full path also adds target/<profile> to the
    # build-tree RPATH, where libservoshell.0.dylib resolves at runtime.
    set(SERVO_LINK_LIB ${SERVO_LINK})
else()
    # The crate is presented as "libservoshell". Cargo still emits libservoshell.so
    # (the crate can't be named `servo` without colliding with its `servo`
    # dependency), but build.rs stamps it with soname libservoshell.so.${SERVO_SOVERSION},
    # and we lay down the versioned libservoshell.so.${SERVO_VERSION} /
    # libservoshell.so.${SERVO_SOVERSION} / libservoshell.so symlinks next to it. These
    # names mirror each servogtkN's VERSION/SOVERSION below.
    set(CARGO_OUTPUT
            ${SERVO_OUTPUT_DIR}/${CMAKE_SHARED_LIBRARY_PREFIX}libservoshell${CMAKE_SHARED_LIBRARY_SUFFIX}
    )
    # Real, versioned file (dereferenced on install) and the soname/dev symlinks.
    set(SERVO_REAL  ${SERVO_OUTPUT_DIR}/libservoshell.so.${SERVO_VERSION})
    set(SERVO_SONAME ${SERVO_OUTPUT_DIR}/libservoshell.so.${SERVO_SOVERSION})
    set(SERVO_LINK  ${SERVO_OUTPUT_DIR}/libservoshell.so)

    # Build the cdylib, then create the libservoshell.so symlink chain in the Cargo
    # output dir (relative targets keep the chain valid after install too).
    add_custom_command(
            OUTPUT ${CARGO_OUTPUT} ${SERVO_REAL} ${SERVO_SONAME} ${SERVO_LINK}
            COMMAND ${RUSTUP_EXECUTABLE} run nightly cargo build ${CARGO_BUILD_FLAGS}
            COMMAND ${CMAKE_COMMAND} -E create_symlink
                    ${CMAKE_SHARED_LIBRARY_PREFIX}libservoshell${CMAKE_SHARED_LIBRARY_SUFFIX} libservoshell.so.${SERVO_VERSION}
            COMMAND ${CMAKE_COMMAND} -E create_symlink libservoshell.so.${SERVO_VERSION} libservoshell.so.${SERVO_SOVERSION}
            COMMAND ${CMAKE_COMMAND} -E create_symlink libservoshell.so.${SERVO_SOVERSION} libservoshell.so
            WORKING_DIRECTORY ${SERVO_OUTPUT_DIR}
            DEPENDS ${CARGO_DEPENDS}
            COMMENT "Building Rust Servo wrapper (cargo build ${CARGO_BUILD_FLAGS}) + libservoshell symlinks"
            VERBATIM
    )

    add_custom_target(SERVO DEPENDS ${CARGO_OUTPUT} ${SERVO_LINK})

    # Link against the libservoshell.so symlink: the linker reads its soname
    # (libservoshell.so.0) and records that as each servogtkN's NEEDED entry. The
    # full path also adds target/<profile> to the build-tree RPATH, where
    # libservoshell.so.0 resolves at runtime.
    set(SERVO_LINK_LIB ${SERVO_LINK})
endif()

# ==========================================================================
# Per-GTK-major library, introspection twin, demo and install rules.
# ==========================================================================
# Builds one variant of the library (servogtk<MAJOR>) plus its demo and, when
# BUILD_GIR is on, a scanner twin and its GIR/typelib. Called once per GTK major
# so the GTK3 and GTK4 variants build side by side.
#
# Arguments:
#   MAJOR       - GTK major version, e.g. 3 or 4 (names all outputs).
#   API_VERSION - GIR nsversion, e.g. 3.0 or 4.0.
#   GTK_PREFIX  - pkg_check_modules prefix to read flags from (GTK3 / GTK4).
#                 <GTK_PREFIX>_UNIX_PRINT_* supplies the demo's optional
#                 gtk-unix-print flags when that module was found.
#   GTK_PKG     - GTK pkg-config module name (gtk+-3.0 / gtk4), for the .pc Requires.
#   GIR_INCLUDE - GObject-introspection dependency, e.g. Gtk-3.0 / Gtk-4.0.
#   SOURCES     - C source files.
#   HEADERS     - public C headers.
function(add_servo_gtk_library)
    set(oneValueArgs MAJOR API_VERSION GTK_PREFIX GTK_PKG GIR_INCLUDE)
    set(multiValueArgs SOURCES HEADERS)
    cmake_parse_arguments(ARG "" "${oneValueArgs}" "${multiValueArgs}" ${ARGN})

    set(lib servogtk${ARG_MAJOR})
    set(gir ${SERVO_GTK_NAMESPACE}-${ARG_API_VERSION}.gir)
    set(typelib ${SERVO_GTK_NAMESPACE}-${ARG_API_VERSION}.typelib)

    # GTK flags, resolved from the pkg_check_modules prefix (GTK3_* / GTK4_*).
    set(gtk_include_dirs  ${${ARG_GTK_PREFIX}_INCLUDE_DIRS})
    set(gtk_libraries     ${${ARG_GTK_PREFIX}_LIBRARIES})
    set(gtk_cflags_other  ${${ARG_GTK_PREFIX}_CFLAGS_OTHER})
    set(gtk_cflags        ${${ARG_GTK_PREFIX}_CFLAGS})

    # pkg_check_modules returns GTK as bare library names (-lgtk-3 ...). The
    # linker only finds them if the -L search path is given too. On distros GTK
    # lives in the default lib dirs, so the link works without it; when GTK sits
    # in a non-default prefix (e.g. macOS with GSharpKit under
    # /Library/Frameworks/GSharpKit/lib) the link fails with "library 'gtk-3' not
    # found". <PREFIX>_LIBRARY_DIRS carries exactly the -L that pkg-config
    # reports, so feeding it to target_link_directories is correct everywhere:
    # redundant (harmless) in the default-path case, required otherwise.
    set(gtk_library_dirs  ${${ARG_GTK_PREFIX}_LIBRARY_DIRS})

    # g-ir-scanner's option parser only accepts preprocessor-style flags
    # (-I/-D/-U) among the compiler flags. GTK4's cflags carry arch/codegen flags
    # (-mfpmath=sse / -msse / -msse2, pulled in via graphene) that make it error
    # with "no such option: -m"; those are irrelevant to introspection. Keep only
    # the flags the scanner understands.
    set(gir_cflags ${gtk_cflags})
    list(FILTER gir_cflags INCLUDE REGEX "^-[IDU]")

    # --- The library --------------------------------------------------------
    add_library(${lib} SHARED
            ${ARG_SOURCES}
            ${ARG_HEADERS}
    )

    target_include_directories(${lib}
            PUBLIC
            ${CMAKE_CURRENT_SOURCE_DIR}
            ${CMAKE_CURRENT_SOURCE_DIR}/servo
            ${gtk_include_dirs}
    )

    target_compile_options(${lib} PRIVATE ${gtk_cflags_other})

    add_dependencies(${lib} SERVO)
    # PUBLIC so the -L propagates to the demo, which also links GTK directly.
    target_link_directories(${lib} PUBLIC ${gtk_library_dirs})
    target_link_libraries(${lib}
            PUBLIC
            ${SERVO_LINK_LIB}
            ${gtk_libraries}
    )
    # pow() for the scroll step; part of the C runtime on Windows.
    if(UNIX AND NOT APPLE)
        target_link_libraries(${lib} PRIVATE m)
    endif()

    # Printing backend for servo_gtk_web_view_print_pdf(). Kept PRIVATE: the
    # public header exposes only plain C types, so consumers do not need these
    # flags and the .pc file gains no new Requires.
    if(GSTREAMER_FOUND)
        target_include_directories(${lib} PRIVATE ${GSTREAMER_INCLUDE_DIRS})
        target_link_directories(${lib} PRIVATE ${GSTREAMER_LIBRARY_DIRS})
        target_link_libraries(${lib} PRIVATE ${GSTREAMER_LIBRARIES})
        target_compile_definitions(${lib} PRIVATE HAVE_GSTREAMER)
    endif()

    if(${ARG_GTK_PREFIX}_UNIX_PRINT_FOUND)
        target_include_directories(${lib} PRIVATE ${${ARG_GTK_PREFIX}_UNIX_PRINT_INCLUDE_DIRS})
        target_link_libraries(${lib} PRIVATE ${${ARG_GTK_PREFIX}_UNIX_PRINT_LIBRARIES})
        target_compile_definitions(${lib} PRIVATE HAVE_GTK_UNIX_PRINT)
        message(STATUS "${lib}: printing via gtk-unix-print (PDF straight to the queue)")
    elseif(WIN32)
        # No gtk-unix-print on Windows: print through the shell's "printto" /
        # "print" verb (ShellExecuteW), choosing the printer with the standard
        # PrintDlgW dialog. gdi32 is for the DEVMODE/DC cleanup PrintDlgW can
        # hand back; GTK4's .pc does not pull it in the way GTK3's does.
        target_link_libraries(${lib} PRIVATE shell32 comdlg32 gdi32)
        message(STATUS "${lib}: printing via the Windows shell print verb")
    else()
        message(STATUS "${lib}: no printing backend, servo_gtk_web_view_can_print() is FALSE")
    endif()

    set_target_properties(${lib} PROPERTIES
            OUTPUT_NAME ${lib}
            VERSION ${SERVO_VERSION}
            SOVERSION ${SERVO_SOVERSION}
            # The installed library finds libservoshell.so.0 (libservoshell.0.dylib
            # on macOS) next to it in the install libdir. The build tree keeps its
            # own RUNPATH (target/<profile>).
            INSTALL_RPATH "${SERVO_ORIGIN}"
    )

    if(BUILD_GIR)
        # --- Introspection scanner twin ------------------------------------
        # g-ir-scanner links a helper program against the target library and RUNS
        # it to dump GObject metadata. Linking the real library pulls in
        # libservoshell (the Servo Rust runtime), whose jemalloc load-time
        # constructor SIGSEGVs inside the scanner's minimal dependency closure (it
        # loads fine in the full demo/CLR process). Introspection never
        # instantiates a webview — it only reads the ServoGtkWebView
        # type/properties/signals from class_init, which never call the
        # servo_webview_* FFI. So build a twin of the library from the same C
        # sources plus no-op FFI stubs (servo-webview-scan-stub.c) with NO
        # dependency on libservoshell, and point the scanner at it. It carries the
        # same OUTPUT_NAME and soname as the real library, so the shared-library
        # recorded in the GIR is correct and consumers load the real runtime at
        # run time. Kept in a separate output dir so it never shadows the real
        # library.
        add_library(${lib}-scan SHARED
                ${ARG_SOURCES}
                servo-webview-scan-stub.c
                ${ARG_HEADERS}
        )

        target_include_directories(${lib}-scan
                PRIVATE
                ${CMAKE_CURRENT_SOURCE_DIR}
                ${CMAKE_CURRENT_SOURCE_DIR}/servo
                ${gtk_include_dirs}
        )

        target_compile_options(${lib}-scan PRIVATE ${gtk_cflags_other})

        # Same printing backend as the real library: the twin compiles the same
        # sources, so it must see the same headers and defines.
        if(${ARG_GTK_PREFIX}_UNIX_PRINT_FOUND)
            target_include_directories(${lib}-scan PRIVATE ${${ARG_GTK_PREFIX}_UNIX_PRINT_INCLUDE_DIRS})
            target_link_libraries(${lib}-scan PRIVATE ${${ARG_GTK_PREFIX}_UNIX_PRINT_LIBRARIES})
            target_compile_definitions(${lib}-scan PRIVATE HAVE_GTK_UNIX_PRINT)
        elseif(WIN32)
            target_link_libraries(${lib}-scan PRIVATE shell32 comdlg32 gdi32)
        endif()
        target_link_directories(${lib}-scan PRIVATE ${gtk_library_dirs})
        target_link_libraries(${lib}-scan PRIVATE ${gtk_libraries})
        if(UNIX AND NOT APPLE)
            target_link_libraries(${lib}-scan PRIVATE m)
        endif()

        set(scan_dir ${CMAKE_CURRENT_BINARY_DIR}/scan${ARG_MAJOR})
        set_target_properties(${lib}-scan PROPERTIES
                OUTPUT_NAME ${lib}
                VERSION ${SERVO_VERSION}
                SOVERSION ${SERVO_SOVERSION}
                LIBRARY_OUTPUT_DIRECTORY ${scan_dir}
        )

        add_custom_command(
                OUTPUT ${CMAKE_CURRENT_BINARY_DIR}/${gir}
                COMMAND
                ${GOBJECT_INTROSPECTION_PREFIX}/bin/g-ir-scanner
                --namespace=${SERVO_GTK_NAMESPACE}
                --nsversion=${ARG_API_VERSION}
                --warn-all
                --identifier-prefix=ServoGtk
                --symbol-prefix=servo_gtk
                --include=${ARG_GIR_INCLUDE}
                --library=${lib}
                --library-path=${scan_dir}
                --output=${CMAKE_CURRENT_BINARY_DIR}/${gir}
                -I${CMAKE_CURRENT_SOURCE_DIR}
                ${ARG_HEADERS}
                ${ARG_SOURCES}
                ${gir_cflags}
                DEPENDS ${lib}-scan
                WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
                VERBATIM
        )

        add_custom_command(
                OUTPUT ${CMAKE_CURRENT_BINARY_DIR}/${typelib}
                COMMAND
                ${GOBJECT_INTROSPECTION_PREFIX}/bin/g-ir-compiler
                ${CMAKE_CURRENT_BINARY_DIR}/${gir}
                --output=${CMAKE_CURRENT_BINARY_DIR}/${typelib}
                DEPENDS ${CMAKE_CURRENT_BINARY_DIR}/${gir}
                VERBATIM
        )

        add_custom_target(gir-gtk${ARG_MAJOR} ALL
                DEPENDS
                ${CMAKE_CURRENT_BINARY_DIR}/${gir}
                ${CMAKE_CURRENT_BINARY_DIR}/${typelib}
        )
    endif() # BUILD_GIR

    # --- Install ------------------------------------------------------------
    install(TARGETS ${lib}
            LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR}
            ARCHIVE DESTINATION ${CMAKE_INSTALL_LIBDIR}
            RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
    )

    install(FILES ${ARG_HEADERS}
            DESTINATION include/${lib}
    )

    # C ABI headers for the Rust wrapper (libservoshell): the webview itself and
    # the loopback HTTP server used to host PDF.js over a real HTTP origin.
    install(FILES servo/servo-webview.h servo/servo-pdf-server.h
            DESTINATION include/${lib}
    )

    # pkg-config file (servogtk3.pc / servogtk4.pc). GTK is a public dependency
    # (the headers include <gtk/gtk.h> and the widget derives GtkDrawingArea), so
    # it goes in Requires. libservoshell is pulled in transitively via the
    # library's NEEDED entry, so consumers only link -l${lib}.
    set(PC_LIB ${lib})
    set(PC_MAJOR ${ARG_MAJOR})
    set(PC_GTK_PKG ${ARG_GTK_PKG})
    configure_file(
            ${CMAKE_CURRENT_SOURCE_DIR}/servogtk.pc.in
            ${CMAKE_CURRENT_BINARY_DIR}/${lib}.pc
            @ONLY
    )
    install(FILES ${CMAKE_CURRENT_BINARY_DIR}/${lib}.pc
            DESTINATION ${CMAKE_INSTALL_LIBDIR}/pkgconfig
    )

    # GIR/typelib are produced by g-ir-scanner against the scanner twin (see
    # above). Kept OPTIONAL so a library install still succeeds even if the
    # introspection data was not built.
    if(BUILD_GIR)
        install(FILES ${CMAKE_CURRENT_BINARY_DIR}/${gir}
                DESTINATION share/gir-1.0
                OPTIONAL
        )

        install(FILES ${CMAKE_CURRENT_BINARY_DIR}/${typelib}
                DESTINATION ${CMAKE_INSTALL_LIBDIR}/girepository-1.0
                OPTIONAL
        )
    endif()

    # --- Demo ---------------------------------------------------------------
    add_executable(${lib}-demo
            demo/servo-gtk${ARG_MAJOR}-demo.c)

    target_include_directories(${lib}-demo
            PRIVATE
            ${CMAKE_CURRENT_SOURCE_DIR}
            ${gtk_include_dirs})

    target_compile_options(${lib}-demo
            PRIVATE
            ${gtk_cflags_other})

    target_link_directories(${lib}-demo
            PRIVATE
            ${gtk_library_dirs})

    target_link_libraries(${lib}-demo
            PRIVATE
            ${lib}
            ${gtk_libraries})

    # Windows hands the main thread a 1-2 MB stack; Linux gives it 8 MB.
    # servo_webview_new() builds the whole engine -- SpiderMonkey, the
    # constellation, the font backend -- on whichever thread calls it, and
    # that is deep enough to matter. A stack overflow there is an SEH
    # exception, so it unwinds nothing and prints nothing: the app simply
    # disappears, which is indistinguishable from any other silent crash.
    #
    # Reserve (not commit) 16 MB, so it costs address space rather than RAM.
    # Embedders that are not these demos have to do the same thing in their
    # own link; the crash filter in servo-diagnostics.rs names this explicitly
    # when it sees STACK_OVERFLOW.
    if(WIN32)
        target_link_options(${lib}-demo PRIVATE -Wl,--stack,16777216)
    endif()

    # Installed to <prefix>/bin, it finds servogtkN + libservoshell in the install
    # libdir via a relative rpath.
    set_target_properties(${lib}-demo PROPERTIES
            INSTALL_RPATH "${SERVO_ORIGIN}/../${CMAKE_INSTALL_LIBDIR}"
    )

    install(TARGETS ${lib}-demo
            RUNTIME DESTINATION ${CMAKE_INSTALL_BINDIR}
    )
endfunction()

add_servo_gtk_library(
        MAJOR       3
        API_VERSION 3.0
        GTK_PREFIX  GTK3
        GTK_PKG     gtk+-3.0
        GIR_INCLUDE Gtk-3.0
        SOURCES     servo-gtk3-view.c servo-gtk-pdf-server.c servo-gtk-permission-request.c
                    servo-gtk-microphone.c servo-gtk-audio-decoder.c
        HEADERS     servo-gtk3-view.h servo-gtk-pdf-server.h servo-gtk-permission-request.h
)

add_servo_gtk_library(
        MAJOR       4
        API_VERSION 4.0
        GTK_PREFIX  GTK4
        GTK_PKG     gtk4
        GIR_INCLUDE Gtk-4.0
        SOURCES     servo-gtk4-view.c servo-gtk-pdf-server.c servo-gtk-permission-request.c
                    servo-gtk-microphone.c servo-gtk-audio-decoder.c
        HEADERS     servo-gtk4-view.h servo-gtk-pdf-server.h servo-gtk-permission-request.h
)

# The Rust cdylib (libservoshell) that both libraries link against is built by
# Cargo, not a CMake target, and is shared, so install it once.
if(WIN32)
    # A Windows DLL is loaded by file name from the executable's directory, so
    # ship it in the runtime (bin) dir alongside servogtkN.dll and the demos.
    install(FILES ${CARGO_OUTPUT}
            DESTINATION ${CMAKE_INSTALL_BINDIR}
    )
elseif(APPLE)
    # Same as the ELF case below, with Apple's alias naming: the version goes
    # before the extension, so the chain is
    # libservoshell.0.5.0.dylib <- libservoshell.0.dylib <- libservoshell.dylib.
    # The middle link is what dependents' install_name resolves to.
    install(FILES ${CARGO_OUTPUT}
            DESTINATION ${CMAKE_INSTALL_LIBDIR}
            RENAME libservoshell.${SERVO_VERSION}.dylib
    )
    install(CODE "
        file(CREATE_LINK libservoshell.${SERVO_VERSION}.dylib \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/${CMAKE_INSTALL_LIBDIR}/libservoshell.${SERVO_SOVERSION}.dylib\" SYMBOLIC)
        file(CREATE_LINK libservoshell.${SERVO_SOVERSION}.dylib     \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/${CMAKE_INSTALL_LIBDIR}/libservoshell.dylib\"   SYMBOLIC)
    ")
else()
    # install(FILES) copies symlinks verbatim, so install the real Cargo output
    # renamed to the versioned name, then recreate the soname/dev symlinks in the
    # install tree — the same layout CMake would generate for a versioned library.
    install(FILES ${CARGO_OUTPUT}
            DESTINATION ${CMAKE_INSTALL_LIBDIR}
            RENAME libservoshell.so.${SERVO_VERSION}
    )
    install(CODE "
        file(CREATE_LINK libservoshell.so.${SERVO_VERSION} \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/${CMAKE_INSTALL_LIBDIR}/libservoshell.so.${SERVO_SOVERSION}\" SYMBOLIC)
        file(CREATE_LINK libservoshell.so.${SERVO_SOVERSION}     \"\$ENV{DESTDIR}\${CMAKE_INSTALL_PREFIX}/${CMAKE_INSTALL_LIBDIR}/libservoshell.so\"   SYMBOLIC)
    ")
endif()
