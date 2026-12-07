/*
 * AudioWorklet for Servo, which has none (0.8.0).
 *
 * Injected by servo-audio-worklet.rs into every document before its own
 * scripts. Pages get context.audioWorklet.addModule(), registerProcessor()
 * and AudioWorkletNode as specified, and their processor code runs
 * unchanged -- 128 frames per process() call, with a MessagePort, sampleRate,
 * currentFrame and currentTime -- but on the page's main thread instead of a
 * real-time audio thread, a few tens of milliseconds behind the graph. That
 * is fine for recording, metering and encoding; not for live effects.
 *
 * Plumbing, all native nodes:
 *   - Input: each node feeds a MediaStreamAudioDestinationNode. The library
 *     taps that node's sink and hands the audio over through exchange(),
 *     which it calls about once per frame with evaluate_javascript.
 *   - Output: what process() writes is scheduled as AudioBufferSourceNodes
 *     into one GainNode per output, which is what the node connects onward.
 *   - Modules are fetched here and evaluated by the library (not with eval,
 *     so the page's CSP does not get in the way) inside a scope that
 *     provides the AudioWorkletGlobalScope names.
 */
(() => {
    'use strict';

    const KEY = Symbol.for('@@SERVO_AUDIO_WORKLET_KEY@@');
    if (globalThis[KEY] !== undefined ||
        typeof BaseAudioContext === 'undefined' ||
        typeof AudioNode === 'undefined' ||
        typeof MediaStreamAudioDestinationNode === 'undefined' ||
        'audioWorklet' in BaseAudioContext.prototype) {
        return;
    }

    const RENDER_QUANTUM = 128;
    /* How far ahead of the context's time the output is scheduled. */
    const OUTPUT_LATENCY = 0.1;

    const nativeConnect = AudioNode.prototype.connect;
    const nativeDisconnect = AudioNode.prototype.disconnect;
    const nativeToString = Function.prototype.toString;
    const nativeAtob = globalThis.atob.bind(globalThis);

    /* Our functions read as native ones, as the APIs they stand in for do. */
    const masked = new WeakMap();
    const mask = (fn, name) => {
        masked.set(fn, name);
        return fn;
    };
    Function.prototype.toString = mask(function toString() {
        const name = masked.get(this);
        if (name !== undefined) {
            return `function ${name}() {\n    [native code]\n}`;
        }
        return nativeToString.call(this);
    }, 'toString');

    /* ------------------------------------------------------------------ */
    /* Per-context state                                                   */
    /* ------------------------------------------------------------------ */

    class ContextState {
        constructor(context) {
            this.context = context;
            this.processors = new Map();
            /* The frame the running process() call renders; set from the
             * node being processed, see run(). */
            this.frame = 0;
            const state = this;
            /* The AudioWorkletGlobalScope names, for module code. */
            this.scope = {
                registerProcessor: mask(function registerProcessor(name, processorCtor) {
                    name = String(name);
                    if (name === '') {
                        throw new DOMException('The processor name is empty', 'NotSupportedError');
                    }
                    if (state.processors.has(name)) {
                        throw new DOMException(`"${name}" is already registered`, 'NotSupportedError');
                    }
                    if (typeof processorCtor !== 'function' ||
                        !(processorCtor.prototype instanceof Object)) {
                        throw new TypeError('The processor constructor is not a constructor');
                    }
                    const descriptors = processorCtor.parameterDescriptors;
                    if (descriptors !== undefined && !Array.isArray(descriptors) &&
                        typeof descriptors[Symbol.iterator] !== 'function') {
                        throw new TypeError('parameterDescriptors is not iterable');
                    }
                    state.processors.set(name, processorCtor);
                }, 'registerProcessor'),
                AudioWorkletProcessor,
                get sampleRate() {
                    return state.context.sampleRate;
                },
                get currentFrame() {
                    return state.frame;
                },
                get currentTime() {
                    return state.frame / state.context.sampleRate;
                },
            };
        }
    }

    const contexts = new WeakMap();
    const contextState = (context) => {
        let state = contexts.get(context);
        if (state === undefined) {
            state = new ContextState(context);
            contexts.set(context, state);
        }
        return state;
    };

    /* ------------------------------------------------------------------ */
    /* Bridge to the library                                               */
    /* ------------------------------------------------------------------ */

    const bridge = {
        /* tap (track) id -> AudioWorkletNode */
        nodes: new Map(),
        /* module id -> { state, resolve, reject } */
        loads: new Map(),
        /* modules fetched, waiting to be evaluated by the library */
        ready: [],
        nextModule: 1,
        /* track id -> { stopped, enabled }, not yet reported */
        tracks: new Map(),
        /* processor errors, for the library's log */
        errors: [],
        /* WeakRefs to the page's getUserMedia audio tracks, for the
         * microphone indicator: one in use while any of them is live. */
        microphones: [],
        /* track id -> { device, resolve }: the input a track asked for, not
         * yet reported; then resolvers waiting for it to be applied. */
        pendingDevices: new Map(),
        sentDevices: [],
        /* The host's device list version, for devicechange. */
        devicesVersion: undefined,
    };
    const microphoneInUse = () => {
        bridge.microphones = bridge.microphones.filter((ref) => {
            const track = ref.deref();
            return track !== undefined && track.readyState === 'live';
        });
        return bridge.microphones.length > 0;
    };
    const logError = (what, error) => {
        if (bridge.errors.length < 20) {
            bridge.errors.push(`${what}: ${error?.name ?? 'Error'}: ${error?.message ?? error}\n${error?.stack ?? ''}`);
        }
    };

    const decodeChannel = (base64) => {
        const binary = nativeAtob(base64);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) {
            bytes[i] = binary.charCodeAt(i);
        }
        return new Float32Array(bytes.buffer);
    };

    Object.defineProperty(globalThis, KEY, {
        value: Object.freeze({
            /* The library's side of the bridge, called about once per frame. */
            exchange(payload) {
                /* Reported last time, applied since: let getUserMedia go on. */
                for (const resolve of bridge.sentDevices.splice(0)) {
                    resolve();
                }
                if (payload.devicesVersion !== undefined) {
                    if (bridge.devicesVersion !== undefined &&
                        payload.devicesVersion !== bridge.devicesVersion &&
                        typeof navigator !== 'undefined' && navigator.mediaDevices) {
                        queueMicrotask(() => navigator.mediaDevices.dispatchEvent(new Event('devicechange')));
                    }
                    bridge.devicesVersion = payload.devicesVersion;
                }
                for (const result of payload.modules || []) {
                    const load = bridge.loads.get(result.id);
                    if (load === undefined) {
                        continue;
                    }
                    bridge.loads.delete(result.id);
                    if (result.error) {
                        load.reject(new DOMException(String(result.error), 'AbortError'));
                    } else {
                        load.resolve();
                    }
                }
                for (const [id, channels] of Object.entries(payload.taps || {})) {
                    const node = bridge.nodes.get(id);
                    if (node !== undefined) {
                        node.render(node, channels.map(decodeChannel));
                    }
                }
                const load = bridge.ready.splice(0);
                const tracks = Object.fromEntries(bridge.tracks);
                bridge.tracks.clear();
                const errors = bridge.errors.splice(0);
                const devices = {};
                for (const [id, { device, resolve }] of bridge.pendingDevices) {
                    devices[id] = device;
                    bridge.sentDevices.push(resolve);
                }
                bridge.pendingDevices.clear();
                return JSON.stringify({
                    active: bridge.nodes.size > 0 || bridge.loads.size > 0 ||
                        bridge.pendingDevices.size > 0 || bridge.sentDevices.length > 0,
                    microphone: microphoneInUse(),
                    taps: [...bridge.nodes.keys()],
                    load,
                    tracks,
                    errors,
                    devices,
                });
            },
            /* The scope module `id` is evaluated in. */
            scopeFor(id) {
                return bridge.loads.get(id).state.scope;
            },
        }),
    });

    /* ------------------------------------------------------------------ */
    /* AudioWorklet                                                        */
    /* ------------------------------------------------------------------ */

    class AudioWorklet {
        constructor(token, context) {
            if (token !== KEY) {
                throw new TypeError('Illegal constructor');
            }
            this._context = context;
        }

        addModule(moduleURL) {
            const state = contextState(this._context);
            return new Promise((resolve, reject) => {
                let url;
                try {
                    url = new URL(moduleURL, document.baseURI).href;
                } catch (e) {
                    reject(new DOMException(`Invalid module URL: ${moduleURL}`, 'SyntaxError'));
                    return;
                }
                const id = bridge.nextModule++;
                bridge.loads.set(id, { state, resolve, reject });
                fetch(url, { credentials: 'same-origin' })
                    .then((response) => {
                        if (!response.ok) {
                            throw new Error(`HTTP ${response.status}`);
                        }
                        return response.text();
                    })
                    .then((source) => bridge.ready.push({ id, source }))
                    .catch((error) => {
                        bridge.loads.delete(id);
                        reject(new DOMException(`Failed to load ${url}: ${error.message}`, 'AbortError'));
                    });
            });
        }
    }
    mask(AudioWorklet, 'AudioWorklet');
    mask(AudioWorklet.prototype.addModule, 'addModule');

    const worklets = new WeakMap();
    Object.defineProperty(BaseAudioContext.prototype, 'audioWorklet', {
        configurable: true,
        enumerable: true,
        get: mask(function audioWorklet() {
            let worklet = worklets.get(this);
            if (worklet === undefined) {
                worklet = new AudioWorklet(KEY, this);
                worklets.set(this, worklet);
            }
            return worklet;
        }, 'audioWorklet'),
    });

    /* ------------------------------------------------------------------ */
    /* AudioWorkletProcessor (worklet scope only)                          */
    /* ------------------------------------------------------------------ */

    let pendingPort = null;

    function AudioWorkletProcessor() {
        if (new.target === undefined) {
            throw new TypeError("Constructor AudioWorkletProcessor requires 'new'");
        }
        if (pendingPort === null) {
            throw new TypeError('Illegal constructor');
        }
        Object.defineProperty(this, 'port', { value: pendingPort, enumerable: true });
        pendingPort = null;
    }
    mask(AudioWorkletProcessor, 'AudioWorkletProcessor');

    /* ------------------------------------------------------------------ */
    /* AudioParam stand-in for parameterDescriptors                         */
    /* ------------------------------------------------------------------ */

    class WorkletParam {
        constructor(descriptor) {
            this.defaultValue = descriptor.defaultValue ?? 0;
            this.minValue = descriptor.minValue ?? -3.4028234663852886e38;
            this.maxValue = descriptor.maxValue ?? 3.4028234663852886e38;
            this.automationRate = descriptor.automationRate ?? 'a-rate';
            this._value = this.defaultValue;
        }
        get value() {
            return this._value;
        }
        set value(value) {
            this._value = Math.min(this.maxValue, Math.max(this.minValue, Number(value)));
        }
        /* Automation is applied at once: there is no sample-accurate timeline. */
        setValueAtTime(value) {
            this.value = value;
            return this;
        }
        linearRampToValueAtTime(value) {
            return this.setValueAtTime(value);
        }
        exponentialRampToValueAtTime(value) {
            return this.setValueAtTime(value);
        }
        setTargetAtTime(value) {
            return this.setValueAtTime(value);
        }
        setValueCurveAtTime(values) {
            return this.setValueAtTime(values[values.length - 1]);
        }
        cancelScheduledValues() {
            return this;
        }
        cancelAndHoldAtTime() {
            return this;
        }
    }

    /* ------------------------------------------------------------------ */
    /* AudioWorkletNode                                                     */
    /* ------------------------------------------------------------------ */

    const internals = new WeakMap();

    class AudioWorkletNode extends EventTarget {
        constructor(context, name, options = {}) {
            super();
            if (!(context instanceof BaseAudioContext)) {
                throw new TypeError('The context is not a BaseAudioContext');
            }
            const state = contextState(context);
            const processorCtor = state.processors.get(String(name));
            if (processorCtor === undefined) {
                throw new DOMException(`"${name}" is not a registered processor`, 'InvalidStateError');
            }
            const numberOfInputs = options.numberOfInputs ?? 1;
            const numberOfOutputs = options.numberOfOutputs ?? 1;
            if (numberOfInputs === 0 && numberOfOutputs === 0) {
                throw new DOMException('A node needs an input or an output', 'NotSupportedError');
            }
            if (numberOfInputs > 1) {
                throw new DOMException('Only one input is supported', 'NotSupportedError');
            }
            const outputChannelCount = options.outputChannelCount;
            if (outputChannelCount !== undefined && outputChannelCount.length !== numberOfOutputs) {
                throw new DOMException('outputChannelCount does not match numberOfOutputs', 'IndexSizeError');
            }

            /* Input: a destination node the library taps. It also clocks a
             * node without inputs, with silence. */
            const tap = context.createMediaStreamDestination();
            tap.channelCount = options.channelCount ?? 2;
            const tapId = tap.stream.getAudioTracks()[0].id;

            const parameters = new Map();
            for (const descriptor of processorCtor.parameterDescriptors ?? []) {
                const param = new WorkletParam(descriptor);
                const initial = options.parameterData?.[descriptor.name];
                if (initial !== undefined) {
                    param.value = initial;
                }
                parameters.set(descriptor.name, param);
            }

            const channel = new MessageChannel();
            const node = {
                self: this,
                context,
                state,
                tap,
                tapId,
                numberOfInputs,
                numberOfOutputs,
                outputChannelCount,
                channelCountMode: options.channelCountMode ?? 'max',
                channelInterpretation: options.channelInterpretation ?? 'speakers',
                outputs: Array.from({ length: numberOfOutputs }, () => context.createGain()),
                outputConnected: new Array(numberOfOutputs).fill(false),
                outputTime: 0,
                inputConnections: 0,
                parameters,
                port: channel.port1,
                processor: null,
                name: String(name),
                alive: true,
                render: (record, channels) => run(record, channels),
                /* This node's render position. Each node has its own, so two
                 * nodes in one context do not advance time twice. */
                frame: Math.round(context.currentTime * context.sampleRate),
            };
            internals.set(this, node);

            /* Spec: the processor gets the options, and its port. Its
             * constructor already sees the right currentTime. */
            state.frame = node.frame;
            pendingPort = channel.port2;
            try {
                node.processor = Reflect.construct(processorCtor, [{
                    numberOfInputs,
                    numberOfOutputs,
                    outputChannelCount,
                    parameterData: options.parameterData,
                    processorOptions: options.processorOptions,
                }]);
            } catch (error) {
                node.alive = false;
                queueMicrotask(() => reportError(node, error));
            } finally {
                pendingPort = null;
            }
            channel.port1.start();
            channel.port2.start();
            if (node.alive) {
                bridge.nodes.set(tapId, node);
            }
        }

        get context() { return internals.get(this).context; }
        get numberOfInputs() { return internals.get(this).numberOfInputs; }
        get numberOfOutputs() { return internals.get(this).numberOfOutputs; }
        get channelCount() { return internals.get(this).tap.channelCount; }
        set channelCount(count) { internals.get(this).tap.channelCount = count; }
        get channelCountMode() { return internals.get(this).channelCountMode; }
        set channelCountMode(mode) { internals.get(this).channelCountMode = String(mode); }
        get channelInterpretation() { return internals.get(this).channelInterpretation; }
        set channelInterpretation(value) { internals.get(this).channelInterpretation = String(value); }
        get parameters() { return internals.get(this).parameters; }
        get port() { return internals.get(this).port; }

        connect(destination, output = 0, input = 0) {
            const node = internals.get(this);
            if (output >= node.numberOfOutputs) {
                throw new DOMException('No such output', 'IndexSizeError');
            }
            node.outputConnected[output] = true;
            return AudioNode.prototype.connect.call(node.outputs[output], destination, 0, input);
        }

        disconnect(...args) {
            const node = internals.get(this);
            if (typeof args[0] === 'number') {
                node.outputConnected[args[0]] = false;
                return nativeDisconnect.call(node.outputs[args[0]]);
            }
            for (const out of node.outputs) {
                AudioNode.prototype.disconnect.apply(out, args);
            }
            if (args.length === 0) {
                node.outputConnected.fill(false);
            }
            return undefined;
        }
    }
    Object.setPrototypeOf(AudioWorkletNode.prototype, AudioNode.prototype);
    let onprocessorerror = null;
    Object.defineProperty(AudioWorkletNode.prototype, 'onprocessorerror', {
        get() { return internals.get(this)?.onprocessorerror ?? onprocessorerror; },
        set(handler) { internals.get(this).onprocessorerror = handler; },
        configurable: true,
        enumerable: true,
    });
    mask(AudioWorkletNode, 'AudioWorkletNode');
    for (const name of ['connect', 'disconnect']) {
        mask(AudioWorkletNode.prototype[name], name);
    }

    const reportError = (node, error) => {
        logError(`processor "${node.name}"`, error);
        node.alive = false;
        bridge.nodes.delete(node.tapId);
        const event = new ErrorEvent('processorerror', {
            message: String(error?.message ?? error),
            error,
        });
        const handler = node.onprocessorerror;
        if (typeof handler === 'function') {
            handler.call(node.self, event);
        }
        node.self.dispatchEvent(event);
    };

    /* Native nodes connecting to, or disconnecting from, a worklet node
     * reach its tap instead. */
    AudioNode.prototype.connect = mask(function connect(destination, ...rest) {
        const node = internals.get(destination);
        if (node === undefined) {
            return nativeConnect.call(this, destination, ...rest);
        }
        nativeConnect.call(this, node.tap, rest[0] ?? 0);
        node.inputConnections++;
        return destination;
    }, 'connect');
    AudioNode.prototype.disconnect = mask(function disconnect(destination, ...rest) {
        const node = internals.get(destination);
        if (node === undefined) {
            return nativeDisconnect.call(this, ...(arguments.length ? [destination, ...rest] : []));
        }
        nativeDisconnect.call(this, node.tap);
        node.inputConnections = Math.max(0, node.inputConnections - 1);
        return undefined;
    }, 'disconnect');

    /* ------------------------------------------------------------------ */
    /* Rendering                                                           */
    /* ------------------------------------------------------------------ */

    /* All channels equal: a mono input the tap upmixed. */
    const isUpmixedMono = (channels) => {
        if (channels.length < 2) {
            return false;
        }
        const [first, ...others] = channels;
        return others.every((other) => {
            for (let i = 0; i < first.length; i++) {
                if (other[i] !== first[i]) {
                    return false;
                }
            }
            return true;
        });
    };

    const outputChannels = (node, index, inputChannels) =>
        node.outputChannelCount?.[index] ??
        (node.numberOfInputs === 1 && node.numberOfOutputs === 1 ? Math.max(1, inputChannels) : 1);

    /* Run `node`'s processor over what its tap collected. */
    const run = (node, channels) => {
        if (!node.alive || channels.length === 0) {
            return;
        }
        const frames = channels[0].length;
        if (frames === 0) {
            return;
        }
        if (node.channelCountMode !== 'explicit' && isUpmixedMono(channels)) {
            channels = channels.slice(0, 1);
        }
        const connected = node.inputConnections > 0;
        const processor = node.processor;
        const process = processor.process;
        if (typeof process !== 'function') {
            reportError(node, new TypeError('process is not a function'));
            return;
        }
        const rendered = node.outputs.map(() => []);
        const state = node.state;

        for (let offset = 0; offset < frames; offset += RENDER_QUANTUM) {
            const inputs = node.numberOfInputs === 0 ? [] : [
                connected ? channels.map((channel) => channel.slice(offset, offset + RENDER_QUANTUM)) : [],
            ];
            const outputs = node.outputs.map((_, index) =>
                Array.from({ length: outputChannels(node, index, channels.length) },
                    () => new Float32Array(RENDER_QUANTUM)));
            state.frame = node.frame;
            const parameters = {};
            for (const [name, param] of node.parameters) {
                parameters[name] = new Float32Array([param.value]);
            }
            let keepAlive;
            try {
                keepAlive = process.call(processor, inputs, outputs, parameters);
            } catch (error) {
                reportError(node, error);
                return;
            }
            node.frame += RENDER_QUANTUM;
            outputs.forEach((output, index) => rendered[index].push(output));
            if (!keepAlive && !connected) {
                /* Spec: an inactive processor with no input stops. */
                node.alive = false;
                bridge.nodes.delete(node.tapId);
                break;
            }
        }
        schedule(node, rendered);
    };

    /* Play what process() wrote, in order, into each output's GainNode. */
    const schedule = (node, rendered) => {
        const context = node.context;
        rendered.forEach((blocks, index) => {
            if (!node.outputConnected[index] || blocks.length === 0) {
                return;
            }
            const channelCount = blocks[0].length;
            const frames = blocks.length * RENDER_QUANTUM;
            const buffer = context.createBuffer(channelCount, frames, context.sampleRate);
            for (let channel = 0; channel < channelCount; channel++) {
                const data = new Float32Array(frames);
                blocks.forEach((block, i) => data.set(block[channel], i * RENDER_QUANTUM));
                buffer.copyToChannel(data, channel);
            }
            if (node.outputTime < context.currentTime) {
                node.outputTime = context.currentTime + OUTPUT_LATENCY;
            }
            const source = context.createBufferSource();
            source.buffer = buffer;
            nativeConnect.call(source, node.outputs[index]);
            source.start(node.outputTime);
            node.outputTime += frames / context.sampleRate;
        });
    };

    /* ------------------------------------------------------------------ */
    /* ScriptProcessorNode                                                  */
    /* ------------------------------------------------------------------ */

    /*
     * Deprecated, but still what libraries such as Meyda use, with no
     * fallback. Same plumbing as AudioWorkletNode: the tap feeds
     * onaudioprocess with bufferSize frames at a time, and the outputBuffer
     * it fills is played into the output GainNode.
     */
    class AudioProcessingEvent extends Event {
        constructor(type, init = {}) {
            super(type, init);
            Object.defineProperties(this, {
                inputBuffer: { value: init.inputBuffer ?? null, enumerable: true },
                outputBuffer: { value: init.outputBuffer ?? null, enumerable: true },
                playbackTime: { value: init.playbackTime ?? 0, enumerable: true },
            });
        }
    }
    mask(AudioProcessingEvent, 'AudioProcessingEvent');

    class ScriptProcessorNode extends EventTarget {
        constructor(token, context, bufferSize, inputChannels, outputChannels) {
            super();
            if (token !== KEY) {
                throw new TypeError('Illegal constructor');
            }
            const tap = context.createMediaStreamDestination();
            tap.channelCount = Math.max(1, inputChannels);
            const tapId = tap.stream.getAudioTracks()[0].id;
            const node = {
                self: this,
                context,
                tap,
                tapId,
                bufferSize,
                inputChannels,
                outputChannels,
                numberOfInputs: 1,
                numberOfOutputs: 1,
                channelCountMode: 'explicit',
                channelInterpretation: 'speakers',
                outputs: [context.createGain()],
                outputConnected: [false],
                outputTime: 0,
                inputConnections: 0,
                /* Collected input not yet handed to onaudioprocess. */
                pending: [],
                frame: Math.round(context.currentTime * context.sampleRate),
                alive: true,
                render: (record, channels) => processScript(record, channels),
            };
            internals.set(this, node);
            bridge.nodes.set(tapId, node);
        }

        get context() { return internals.get(this).context; }
        get numberOfInputs() { return 1; }
        get numberOfOutputs() { return 1; }
        get bufferSize() { return internals.get(this).bufferSize; }
        get channelCount() { return internals.get(this).inputChannels; }
        set channelCount(count) {
            if (count !== internals.get(this).inputChannels) {
                throw new DOMException('channelCount cannot be changed', 'NotSupportedError');
            }
        }
        get channelCountMode() { return 'explicit'; }
        set channelCountMode(mode) {
            if (mode !== 'explicit') {
                throw new DOMException('channelCountMode cannot be changed', 'NotSupportedError');
            }
        }
        get channelInterpretation() { return internals.get(this).channelInterpretation; }
        set channelInterpretation(value) { internals.get(this).channelInterpretation = String(value); }
        get onaudioprocess() { return internals.get(this).onaudioprocess ?? null; }
        set onaudioprocess(handler) {
            internals.get(this).onaudioprocess = typeof handler === 'function' ? handler : null;
        }
    }
    ScriptProcessorNode.prototype.connect = AudioWorkletNode.prototype.connect;
    ScriptProcessorNode.prototype.disconnect = AudioWorkletNode.prototype.disconnect;
    Object.setPrototypeOf(ScriptProcessorNode.prototype, AudioNode.prototype);
    mask(ScriptProcessorNode, 'ScriptProcessorNode');

    const SCRIPT_BUFFER_SIZES = [256, 512, 1024, 2048, 4096, 8192, 16384];
    if (!('createScriptProcessor' in BaseAudioContext.prototype))
    Object.defineProperty(BaseAudioContext.prototype, 'createScriptProcessor', {
        configurable: true, enumerable: true, writable: true,
        value: mask(function createScriptProcessor(bufferSize = 0, inputChannels = 2, outputChannels = 2) {
            if (bufferSize === 0) {
                bufferSize = 1024;
            }
            if (!SCRIPT_BUFFER_SIZES.includes(bufferSize)) {
                throw new DOMException(`Invalid bufferSize ${bufferSize}`, 'IndexSizeError');
            }
            if (inputChannels === 0 && outputChannels === 0) {
                throw new DOMException('Needs input or output channels', 'IndexSizeError');
            }
            if (inputChannels > 32 || outputChannels > 32) {
                throw new DOMException('Too many channels', 'IndexSizeError');
            }
            return new ScriptProcessorNode(KEY, this, bufferSize, inputChannels, outputChannels);
        }, 'createScriptProcessor'),
    });

    /* Hand `node`'s collected input to onaudioprocess, bufferSize at a time. */
    const processScript = (node, channels) => {
        const context = node.context;
        const size = node.bufferSize;
        const connected = node.inputConnections > 0;
        const count = Math.max(1, node.inputChannels);
        /* Collect, as many channels as the node has (the tap already mixed). */
        for (let c = 0; c < count; c++) {
            const incoming = connected ? (channels[c] ?? channels[0]) : new Float32Array(channels[0].length);
            const previous = node.pending[c] ?? new Float32Array(0);
            const joined = new Float32Array(previous.length + incoming.length);
            joined.set(previous);
            joined.set(incoming, previous.length);
            node.pending[c] = joined;
        }
        const rendered = [];
        while (node.pending[0].length >= size) {
            const inputBuffer = context.createBuffer(count, size, context.sampleRate);
            for (let c = 0; c < count; c++) {
                inputBuffer.copyToChannel(node.pending[c].subarray(0, size), c);
                node.pending[c] = node.pending[c].slice(size);
            }
            const outputBuffer = context.createBuffer(Math.max(1, node.outputChannels), size, context.sampleRate);
            const event = new AudioProcessingEvent('audioprocess', {
                inputBuffer,
                outputBuffer,
                playbackTime: node.frame / context.sampleRate + OUTPUT_LATENCY,
            });
            node.frame += size;
            try {
                if (node.onaudioprocess) {
                    node.onaudioprocess.call(node.self, event);
                }
                node.self.dispatchEvent(event);
            } catch (error) {
                /* As an event listener's would: reported, and the node goes on. */
                logError('ScriptProcessorNode onaudioprocess', error);
                queueMicrotask(() => { throw error; });
            }
            const blocks = [];
            for (let offset = 0; offset < size; offset += RENDER_QUANTUM) {
                const block = [];
                for (let c = 0; c < outputBuffer.numberOfChannels; c++) {
                    block.push(outputBuffer.getChannelData(c).slice(offset, offset + RENDER_QUANTUM));
                }
                blocks.push(block);
            }
            rendered.push(...blocks);
        }
        schedule(node, [rendered]);
    };

    /* ------------------------------------------------------------------ */
    /* MediaStreamTrack / MediaStream                                       */
    /* ------------------------------------------------------------------ */

    /*
     * Servo's MediaStreamTrack has only kind, id and clone(); pages check
     * readyState, label, getSettings() and call stop() all the time. The
     * missing members are filled in here. stop() and enabled are reported to
     * the library, so a stopped or disabled microphone track really carries
     * silence and a stopped one lets the microphone close.
     */
    if (typeof MediaStreamTrack !== 'undefined' && !('readyState' in MediaStreamTrack.prototype)) {
        const trackStates = new WeakMap();
        const trackState = (track) => {
            let state = trackStates.get(track);
            if (state === undefined) {
                state = { ended: false, enabled: true, label: '', constraints: {}, handlers: {} };
                trackStates.set(track, state);
            }
            return state;
        };
        const report = (track) => {
            const state = trackState(track);
            bridge.tracks.set(track.id, { stopped: state.ended, enabled: state.enabled });
        };
        const isAudio = (track) => track.kind === 'audio';
        const proto = MediaStreamTrack.prototype;
        const accessor = (name, get, set) => {
            Object.defineProperty(proto, name, {
                configurable: true,
                enumerable: true,
                get: mask(get, `get ${name}`),
                ...(set ? { set: mask(set, `set ${name}`) } : {}),
            });
        };
        accessor('label', function () { return trackState(this).label; });
        accessor('enabled', function () { return trackState(this).enabled; }, function (value) {
            const state = trackState(this);
            state.enabled = Boolean(value);
            report(this);
        });
        accessor('muted', function () { return false; });
        accessor('readyState', function () { return trackState(this).ended ? 'ended' : 'live'; });
        accessor('contentHint', function () { return trackState(this).contentHint ?? ''; }, function (value) {
            trackState(this).contentHint = String(value);
        });
        for (const type of ['ended', 'mute', 'unmute']) {
            accessor(`on${type}`, function () { return trackState(this).handlers[type] ?? null; }, function (handler) {
                const state = trackState(this);
                if (state.handlers[type]) {
                    this.removeEventListener(type, state.handlers[type]);
                }
                state.handlers[type] = typeof handler === 'function' ? handler : null;
                if (state.handlers[type]) {
                    this.addEventListener(type, state.handlers[type]);
                }
            });
        }
        const methods = {
            stop() {
                const state = trackState(this);
                if (!state.ended) {
                    state.ended = true;
                    report(this);
                }
            },
            getSettings() {
                if (!isAudio(this)) {
                    return { deviceId: 'default', groupId: '' };
                }
                return {
                    deviceId: trackState(this).deviceId ?? 'default',
                    groupId: trackState(this).groupId ?? '',
                    channelCount: 1,
                    sampleRate: 48000,
                    sampleSize: 32,
                    echoCancellation: false,
                    autoGainControl: false,
                    noiseSuppression: false,
                    latency: 0.01,
                };
            },
            getCapabilities() {
                if (!isAudio(this)) {
                    return { deviceId: 'default', groupId: '' };
                }
                return {
                    deviceId: trackState(this).deviceId ?? 'default',
                    groupId: trackState(this).groupId ?? '',
                    channelCount: { min: 1, max: 1 },
                    sampleRate: { min: 48000, max: 48000 },
                    sampleSize: { min: 32, max: 32 },
                    echoCancellation: [false],
                    autoGainControl: [false],
                    noiseSuppression: [false],
                };
            },
            getConstraints() {
                return { ...trackState(this).constraints };
            },
            applyConstraints(constraints = {}) {
                trackState(this).constraints = { ...constraints };
                return Promise.resolve();
            },
        };
        for (const [name, fn] of Object.entries(methods)) {
            Object.defineProperty(proto, name, {
                configurable: true, enumerable: true, writable: true, value: mask(fn, name),
            });
        }
        /* A clone starts out with the original's state. */
        const nativeClone = proto.clone;
        Object.defineProperty(proto, 'clone', {
            configurable: true, enumerable: true, writable: true,
            value: mask(function clone() {
                const copy = nativeClone.call(this);
                const state = trackState(this);
                trackStates.set(copy, { ...state, handlers: {}, constraints: { ...state.constraints } });
                if (state.microphone) {
                    bridge.microphones.push(new WeakRef(copy));
                }
                return copy;
            }, 'clone'),
        });

        /*
         * getUserMedia: the input the page asks for (audio.deviceId -- Servo's
         * own getUserMedia ignores it), the device label the tracks carry,
         * and the indicator. enumerateDevices: hide ids and labels until the
         * page may use the microphone, as browsers do.
         */
        if (typeof MediaDevices !== 'undefined' && MediaDevices.prototype.getUserMedia) {
            const nativeGetUserMedia = MediaDevices.prototype.getUserMedia;
            const nativeEnumerate = MediaDevices.prototype.enumerateDevices;
            const inputs = async (devices) =>
                (await nativeEnumerate.call(devices).catch(() => [])).filter((d) => d.kind === 'audioinput');
            /* { id, exact } from a deviceId constraint, or null. */
            const requestedDevice = (audio) => {
                if (audio === null || typeof audio !== 'object') {
                    return null;
                }
                const first = (value) => (Array.isArray(value) ? value[0] : value);
                const constraint = audio.deviceId;
                if (constraint === undefined || constraint === null) {
                    return null;
                }
                if (typeof constraint === 'object' && !Array.isArray(constraint)) {
                    if (constraint.exact !== undefined) {
                        return { id: String(first(constraint.exact)), exact: true };
                    }
                    return constraint.ideal !== undefined ? { id: String(first(constraint.ideal)), exact: false } : null;
                }
                return { id: String(first(constraint)), exact: false };
            };
            const overconstrained = (constraint) => {
                const error = new DOMException(`No device satisfies the ${constraint} constraint`,
                    'OverconstrainedError');
                Object.defineProperty(error, 'constraint', { value: constraint, enumerable: true });
                return error;
            };
            Object.defineProperty(MediaDevices.prototype, 'getUserMedia', {
                configurable: true, enumerable: true, writable: true,
                value: mask(function getUserMedia(constraints) {
                    const devices = this;
                    return (async () => {
                        const wanted = requestedDevice(constraints?.audio);
                        let chosen = null;
                        if (wanted !== null) {
                            const match = (await inputs(devices)).find((d) => d.deviceId === wanted.id);
                            if (match === undefined && wanted.exact) {
                                throw overconstrained('deviceId');
                            }
                            chosen = match?.deviceId ?? null;
                        }
                        const stream = await nativeGetUserMedia.call(devices, constraints);
                        const list = await inputs(devices);
                        /* The default is listed first. */
                        const device = list.find((d) => d.deviceId === chosen) ?? list[0];
                        const applied = [];
                        for (const track of stream.getAudioTracks()) {
                            const state = trackState(track);
                            state.label = device?.label ?? 'Microphone';
                            state.deviceId = device?.deviceId ?? 'default';
                            state.groupId = device?.groupId ?? '';
                            state.microphone = true;
                            bridge.microphones.push(new WeakRef(track));
                            if (chosen !== null) {
                                applied.push(new Promise((resolve) =>
                                    bridge.pendingDevices.set(track.id, { device: chosen, resolve })));
                            }
                        }
                        /* Until the library switched capture to it (or gave up). */
                        await Promise.race([Promise.all(applied), new Promise((r) => setTimeout(r, 1000))]);
                        return stream;
                    })();
                }, 'getUserMedia'),
            });

            /* The engine's MediaDeviceInfo has no group id: the library
             * appends it to the label, after a NUL. Split it here; and blank
             * what a page may not see yet (hidden). */
            const blanked = new WeakSet();
            if (typeof MediaDeviceInfo !== 'undefined') {
                const proto = MediaDeviceInfo.prototype;
                const native = {};
                for (const name of ['deviceId', 'kind', 'label', 'groupId']) {
                    native[name] = Object.getOwnPropertyDescriptor(proto, name);
                }
                const parts = (d) => {
                    const raw = native.label.get.call(d);
                    const at = raw.indexOf('\0');
                    return at < 0 ? [raw, native.groupId.get.call(d)] : [raw.slice(0, at), raw.slice(at + 1)];
                };
                const members = {
                    deviceId(d) { return blanked.has(d) ? '' : native.deviceId.get.call(d); },
                    label(d) { return blanked.has(d) ? '' : parts(d)[0]; },
                    groupId(d) { return blanked.has(d) ? '' : parts(d)[1]; },
                };
                if (Object.values(native).every((descriptor) => descriptor?.get !== undefined)) {
                    for (const [name, read] of Object.entries(members)) {
                        const get = function () {
                            return read(this);
                        };
                        Object.defineProperty(get, 'name', { value: `get ${name}` });
                        Object.defineProperty(proto, name, {
                            configurable: native[name].configurable, enumerable: native[name].enumerable,
                            get: mask(get, `get ${name}`),
                        });
                    }
                    Object.defineProperty(proto, 'toJSON', {
                        configurable: true, enumerable: true, writable: true,
                        value: mask(function toJSON() {
                            return { deviceId: this.deviceId, kind: this.kind, label: this.label, groupId: this.groupId };
                        }, 'toJSON'),
                    });
                }
            }
            const hidden = (d) => {
                blanked.add(d);
                return d;
            };
            Object.defineProperty(MediaDevices.prototype, 'enumerateDevices', {
                configurable: true, enumerable: true, writable: true,
                value: mask(async function enumerateDevices() {
                    const list = await nativeEnumerate.call(this);
                    let granted = false;
                    try {
                        granted = (await navigator.permissions.query({ name: 'microphone' })).state === 'granted';
                    } catch (e) {
                        granted = false;
                    }
                    if (granted) {
                        return list;
                    }
                    /* One entry per kind, without id or label. */
                    const seen = new Set();
                    return list.filter((d) => !seen.has(d.kind) && seen.add(d.kind)).map(hidden);
                }, 'enumerateDevices'),
            });
        }
    }

    if (typeof MediaStream !== 'undefined' && !('active' in MediaStream.prototype)) {
        const streamIds = new WeakMap();
        const newId = () => (typeof crypto !== 'undefined' && crypto.randomUUID
            ? crypto.randomUUID()
            : Array.from({ length: 4 }, () => Math.random().toString(16).slice(2, 10)).join('-'));
        Object.defineProperty(MediaStream.prototype, 'id', {
            configurable: true, enumerable: true,
            get: mask(function id() {
                let value = streamIds.get(this);
                if (value === undefined) {
                    value = newId();
                    streamIds.set(this, value);
                }
                return value;
            }, 'get id'),
        });
        Object.defineProperty(MediaStream.prototype, 'active', {
            configurable: true, enumerable: true,
            get: mask(function active() {
                return this.getTracks().some((track) => track.readyState === 'live');
            }, 'get active'),
        });
    }

    Object.defineProperty(globalThis, 'AudioWorkletNode', {
        value: AudioWorkletNode, writable: true, configurable: true, enumerable: false,
    });
    Object.defineProperty(globalThis, 'AudioWorklet', {
        value: AudioWorklet, writable: true, configurable: true, enumerable: false,
    });
    for (const [name, value] of [['ScriptProcessorNode', ScriptProcessorNode],
                                 ['AudioProcessingEvent', AudioProcessingEvent]]) {
        if (!(name in globalThis)) {
            Object.defineProperty(globalThis, name, {
                value, writable: true, configurable: true, enumerable: false,
            });
        }
    }
})();
