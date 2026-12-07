import { useCallback, useEffect, useRef, useState } from 'react';
import {
	ArrowRightOutlined,
	FileTextOutlined,
	InboxOutlined,
	FolderOpenOutlined,
} from '@ant-design/icons';
import { Button, Checkbox, ConfigProvider, Form, Input, InputNumber, Radio } from 'antd';
import { Channel, invoke, isTauri } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open } from '@tauri-apps/plugin-dialog';
import './App.css';

type FileInfo = {
	path: string;
	name: string;
	extension: string;
	directory: string;
	size: number;
	lines: number;
	version: string;
	encoding: string | null;
	dataLines: number;
};

type Mode = 'parts' | 'lines';
type Operation = 'idle' | 'choosing' | 'inspecting' | 'splitting';
type SplitResult = {
	files: number;
	sourceDeleted: boolean;
	deletionError: string | null;
};
type CompletedSplit = SplitResult & { directory: string; lines: number };
type SplitSettings = Record<Mode, number | null> & {
	startNumber: number | null;
	baseName: string;
	deleteSource: boolean;
};

const initialSettings: SplitSettings = {
	parts: 5,
	lines: 250000,
	startNumber: 1,
	baseName: '',
	deleteSource: true,
};
const invalidName = /[\\/:*?"<>|\p{Cc}]/u;
const numberFormat = new Intl.NumberFormat('zh-CN');

function formatRows(rows: number) {
	if (rows < 10_000) return `${numberFormat.format(rows)}行`;
	const rest = rows % 10_000;
	return `${numberFormat.format(Math.floor(rows / 10_000))}万${rest ? String(rest).padStart(4, '0') : ''}行`;
}

function formatSize(bytes: number) {
	if (bytes < 1024) return `${bytes} B`;
	if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(1)} KB`;
	if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
	return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

function validFilename(value: string) {
	return (
		value !== '' && value !== '.' && value !== '..' && !invalidName.test(value)
	);
}

function integerRule(min: number, max: number, message: string) {
	return {
		validator: (_: unknown, value: number | null) =>
			value !== null &&
			Number.isSafeInteger(value) &&
			value >= min &&
			value <= max
				? Promise.resolve()
				: Promise.reject(new Error(message)),
	};
}

function App() {
	const [form] = Form.useForm<SplitSettings>();
	const [source, setSource] = useState<FileInfo | null>(null);
	const [customDirectory, setCustomDirectory] = useState<string | null>(null);
	const [mode, setMode] = useState<Mode>('parts');
	const [operation, setOperation] = useState<Operation>('idle');
	const [processedRows, setProcessedRows] = useState(0);
	const [dragging, setDragging] = useState(false);
	const [error, setError] = useState('');
	const [result, setResult] = useState<CompletedSplit | null>(null);
	const activeOperation = useRef<Operation>('idle');

	const setActiveOperation = useCallback((next: Operation) => {
		activeOperation.current = next;
		setOperation(next);
	}, []);

	const inspectFile = useCallback(
		async (path: string) => {
			setActiveOperation('inspecting');
			setError('');
			setSource(null);
			setResult(null);
			try {
				const info = await invoke<FileInfo>('inspect_file', { path });
				setSource(info);
				form.setFieldValue('baseName', info.name);
			} catch (reason) {
				setError(String(reason));
			} finally {
				setActiveOperation('idle');
			}
		},
		[form, setActiveOperation],
	);

	useEffect(() => {
		if (!isTauri()) return;
		let disposed = false;
		const listener = getCurrentWebview().onDragDropEvent(({ payload }) => {
			if (disposed) return;
			if (payload.type === 'leave' || payload.type === 'drop')
				setDragging(false);
			if (activeOperation.current !== 'idle') return;
			if (payload.type === 'enter') setDragging(true);
			if (payload.type !== 'drop') return;
			if (payload.paths.length === 1) void inspectFile(payload.paths[0]);
			else setError('每次请选择一个源文件');
		});
		void listener.catch((reason) => {
			if (!disposed) setError(`无法启用文件拖放 ${String(reason)}`);
		});
		return () => {
			disposed = true;
			void listener.then(
				(unlisten) => unlisten(),
				() => {},
			);
		};
	}, [inspectFile]);

	const busy = operation !== 'idle';
	const splitting = operation === 'splitting';
	const directory =
		customDirectory ?? source?.directory ?? result?.directory ?? '';
	const total = source?.dataLines ?? 0;
	const hasHeader = source != null && source.extension.toLowerCase() !== '.txt';
	const maxAmount =
		mode === 'parts' && total > 0 ? total : Number.MAX_SAFE_INTEGER;

	async function chooseSource() {
		if (activeOperation.current !== 'idle') return;
		setActiveOperation('choosing');
		try {
			const path = await open({
				title: '选择源文件',
				multiple: false,
				filters: [{ name: '表格和文本', extensions: ['csv', 'xlsx', 'txt'] }],
			});
			if (path) await inspectFile(path);
		} catch (reason) {
			setError(`无法打开文件选择器 ${String(reason)}`);
		} finally {
			setActiveOperation('idle');
		}
	}

	async function chooseDirectory() {
		if (activeOperation.current !== 'idle') return;
		setActiveOperation('choosing');
		try {
			const path = await open({
				title: '选择输出文件夹',
				directory: true,
				defaultPath: directory || undefined,
			});
			if (path) {
				setCustomDirectory(path);
				setError('');
			}
		} catch (reason) {
			setError(`无法选择输出文件夹 ${String(reason)}`);
		} finally {
			setActiveOperation('idle');
		}
	}

	async function splitFile(values: SplitSettings) {
		if (activeOperation.current !== 'idle' || !source || total === 0) return;
		const splitAmount = values[mode] ?? 0;
		const firstNumber = values.startNumber ?? 0;
		const count =
			mode === 'parts' ? splitAmount : Math.ceil(total / splitAmount);
		if (!Number.isSafeInteger(firstNumber + count - 1)) {
			setError('输出文件序号超出支持范围');
			return;
		}

		setError('');
		setProcessedRows(0);
		setActiveOperation('splitting');
		try {
			const progress = new Channel<number>();
			progress.onmessage = setProcessedRows;
			const completed = await invoke<SplitResult>('split_file', {
				request: {
					path: source.path,
					version: source.version,
					encoding: source.encoding,
					dataLines: source.dataLines,
					outputDirectory: directory,
					baseName: values.baseName.trim(),
					deleteSource: values.deleteSource,
					startNumber: firstNumber,
					mode,
					amount: splitAmount,
				},
				progress,
			});
			setResult({ ...completed, lines: total, directory });
			setSource(null);
		} catch (reason) {
			setError(String(reason));
		} finally {
			setActiveOperation('idle');
		}
	}

	return (
		<main className='workspace'>
			<h1 className='visually-hidden'>表格分割助手</h1>
			<ConfigProvider
				theme={{
					token: {
						colorPrimary: '#1557ad',
						colorText: '#14243b',
						colorTextSecondary: '#506277',
						colorBorder: '#a1b1c4',
						borderRadius: 8,
						controlHeight: 34,
						fontFamily:
							'Inter, -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", sans-serif',
					},
				}}
			>
				<Form<SplitSettings>
					className='split-form'
					name='split'
					form={form}
					onFinish={(values) => void splitFile(values)}
					initialValues={initialSettings}
					disabled={busy}
					colon={false}
					requiredMark={false}
					layout='horizontal'
					labelAlign='left'
					scrollToFirstError={{ focus: true }}
				>
					<section>
						<button
							type='button'
							disabled={busy}
							className={`dropzone${dragging ? ' is-dragging' : ''}${source ? ' has-source' : ''}`}
							onClick={() => void chooseSource()}
							aria-describedby={
								hasHeader || (source && total === 0) ? 'source-hint' : undefined
							}
						>
							{source ? (
								<>
									<span className='file-mark' aria-hidden='true'>
										<FileTextOutlined />
									</span>
									<span className='file-info'>
										<strong title={`${source.name}${source.extension}`}>
											{source.name}
											{source.extension}
										</strong>
										<small>
											{formatSize(source.size)}
											{source.encoding &&
												` · ${source.encoding === 'gb18030' ? 'GBK / GB18030' : source.encoding}`}
										</small>
									</span>
									<span className='file-total'>
										<strong>{formatRows(source.lines)}</strong>
										<small>更换文件</small>
									</span>
								</>
							) : (
								<>
									<span className='upload-mark' aria-hidden='true'>
										<InboxOutlined />
									</span>
									<strong>
										{operation === 'inspecting'
											? '正在统计行数…'
											: dragging
												? '松开以添加文件'
												: '拖入文件或点击选择'}
									</strong>
									<small>支持 CSV、XLSX 和 TXT 文件</small>
								</>
							)}
						</button>
						{source && (hasHeader || total === 0) && (
							<p id='source-hint' className='hint'>
								{total === 0
									? '文件没有可分割的数据行'
									: `${formatRows(total)}数据。${source.extension.toLowerCase() === '.xlsx' ? '各工作表保留表头，公式使用已保存的值。' : '每份保留表头。'}`}
							</p>
						)}
					</section>

					<fieldset className='mode-section'>
						<legend className='visually-hidden'>分割方式</legend>
						<Radio.Group
							name='split-mode'
							value={mode}
							onChange={(event) => setMode(event.target.value)}
						>
							<Radio value='parts'>按份数切片</Radio>
							<Radio value='lines'>按行数切片</Radio>
						</Radio.Group>
					</fieldset>

					<Form.Item
						className='compact-settings-item'
						name='baseName'
						label='输出文件名'
						rules={[
							{
								validator: (_, value: string | undefined) =>
									validFilename(value?.trim() ?? '')
										? Promise.resolve()
										: Promise.reject(
												new Error('请输入文件名，避免使用路径分隔符或特殊字符'),
											),
							},
						]}
					>
						<Input
							autoComplete='off'
							spellCheck={false}
							placeholder='默认使用源文件名'
						/>
					</Form.Item>

					<Form.Item
						className='compact-settings-item'
						name='startNumber'
						label='起始序号'
						rules={[
							integerRule(0, Number.MAX_SAFE_INTEGER, '请输入有效的非负整数'),
						]}
					>
						<InputNumber
							min={0}
							max={Number.MAX_SAFE_INTEGER}
							precision={0}
							controls={false}
						/>
					</Form.Item>

					<Form.Item
						className='compact-settings-item'
						key={mode}
						name={mode}
						label={
							mode === 'parts'
								? '分割份数'
								: hasHeader
									? '每份数据行数'
									: '每份行数'
						}
						rules={[
							integerRule(
								1,
								maxAmount,
								`请输入 1 到 ${numberFormat.format(maxAmount)} 之间的整数`,
							),
						]}
					>
						<InputNumber
							min={1}
							max={maxAmount}
							precision={0}
							controls={false}
						/>
					</Form.Item>

					<Form.Item className='compact-settings-item' label='保存位置' htmlFor='output-directory'>
						<div className='destination'>
							<Button
								id='output-directory'
								htmlType='button'
								icon={<FolderOpenOutlined />}
								onClick={() => void chooseDirectory()}
								aria-describedby={directory ? 'output-path' : undefined}
							>
								选择输出位置
							</Button>
							{directory && (
								<span
									id='output-path'
									className='directory-path'
									title={directory}
								>
									{directory}
								</span>
							)}
						</div>
					</Form.Item>

					<Form.Item name='deleteSource' valuePropName='checked' noStyle>
						<Checkbox className='delete-source-checkbox'>
							分割完成后删除源文件
						</Checkbox>
					</Form.Item>

					<span className='visually-hidden' role='status'>
						{source && operation === 'idle'
							? `已读取 ${source.name}${source.extension}，共 ${formatRows(source.lines)}`
							: ''}
					</span>
					{splitting && (
						<progress aria-label='分割进度' max={total} value={processedRows} />
					)}
					{error && (
						<p className='feedback error' role='alert'>
							{error}
						</p>
					)}
					{result && (
						<p
							className={`feedback ${result.deletionError ? 'error' : 'success'}`}
							role='status'
						>
							已保存 {numberFormat.format(result.files)} 个文件，已处理{' '}
							{formatRows(result.lines)}。
							{result.deletionError
								? `源文件删除失败：${result.deletionError}`
								: result.sourceDeleted
									? '源文件已删除'
									: '源文件已保留'}
						</p>
					)}
					<footer className='actions'>
						<Button
							type='primary'
							htmlType='submit'
							disabled={busy || total === 0}
							loading={splitting}
							icon={<ArrowRightOutlined />}
							iconPlacement='end'
						>
							{splitting ? '正在分割…' : '开始分割'}
						</Button>
					</footer>
				</Form>
			</ConfigProvider>
		</main>
	);
}

export default App;
